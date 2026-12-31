"""Capture an ethrex fork comparison alongside canonical Streams analytics."""

import argparse
import hashlib
import json
import math
import sys
import time
import uuid
from contextlib import closing
from urllib.parse import urlsplit
from urllib.request import Request, urlopen

import indexer as idx


def rpc(url, method, params):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    request = Request(url, body.encode(), {"Content-Type": "application/json"})
    with urlopen(request, timeout=30) as response:
        raw = response.read(idx.MAX_FRAME_BYTES + 1)
    if len(raw) > idx.MAX_FRAME_BYTES:
        raise ValueError("fork response exceeds 64 MiB")
    msg = json.loads(raw)
    return result(msg, method)


def result(msg, method):
    if msg.get("jsonrpc") != "2.0" or msg.get("id") != 1 or "error" in msg:
        raise ValueError(f"{method} failed: {msg.get('error', 'invalid RPC envelope')}")
    return msg["result"]


def capture(store, url, before, after):
    chain = idx._require_hex_u256(rpc(url, "eth_chainId", []), "chainId")[1]
    check_chain(store, chain)
    diff = rpc(url, "ethrex_branchDiff", [before, after])
    return save_diff(store, chain, before, after, diff)


def check_chain(store, chain):
    pinned = store.get_chain_id()
    if pinned is not None and pinned != chain:
        raise ValueError(f"fork chain {chain} differs from indexed chain {pinned}")


def save_diff(store, chain, before, after, diff, *, previous=None, event=None):
    if diff["truncated"] is not False:
        raise ValueError("refusing incomplete branch diff")
    heads = []
    for side, name in (("beforeBranch", before), ("afterBranch", after)):
        head = diff[side]
        if head["name"] != name:
            raise ValueError(f"unexpected {side}")
        heads.extend(
            (
                name,
                idx._require_hex_u256(head["blockNumber"], "blockNumber")[1],
                idx._require_hex32(head["blockHash"], "blockHash"),
                idx._require_hex32(head["stateRoot"], "stateRoot"),
            )
        )

    # Overrides can change state without mining, so head hashes alone are insufficient.
    digest = hashlib.sha256(
        json.dumps([chain, diff], sort_keys=True).encode()
    ).hexdigest()
    if digest == previous:
        return digest
    accounts, slots = [], []
    for account in diff["accounts"]:
        address = idx._require_hex20(account["address"], "address")
        status = account["status"]
        if status not in ("created", "modified", "destroyed") or account.get(
            "storageCleared"
        ):
            raise ValueError("invalid or incomplete account change")
        row = [digest, address, status]
        for side in ("before", "after"):
            row.extend(
                (
                    idx._require_hex_u256(account["balance"][side], "balance")[0],
                    str(
                        idx._require_nonneg_int(
                            account["nonce"][side], "nonce", max_val=idx.MAX_U64
                        )
                    ),
                    idx._require_hex32(account["codeHash"][side], "codeHash"),
                )
            )
        accounts.append(row)
        for slot, values in account["storage"].items():
            slots.append(
                (
                    digest,
                    address,
                    idx._require_hex32(slot, "slot"),
                    idx._require_hex_u256(values["before"], "before")[0],
                    idx._require_hex_u256(values["after"], "after")[0],
                )
            )
    if (len(accounts), len(slots)) != (diff["accountCount"], diff["storageSlotCount"]):
        raise ValueError("branch diff counts disagree with payload")

    store._begin()
    try:
        db = store._conn
        db.execute("""CREATE TABLE IF NOT EXISTS fork_runs (
            run_id TEXT PRIMARY KEY, chain_id TEXT, before_branch TEXT, before_height BIGINT,
            before_hash TEXT, before_root TEXT, after_branch TEXT, after_height BIGINT,
            after_hash TEXT, after_root TEXT)""")
        db.execute("""CREATE TABLE IF NOT EXISTS fork_accounts (
            run_id TEXT, address TEXT, status TEXT,
            before_balance TEXT, before_nonce TEXT, before_code_hash TEXT,
            after_balance TEXT, after_nonce TEXT, after_code_hash TEXT,
            PRIMARY KEY (run_id, address))""")
        db.execute("""CREATE TABLE IF NOT EXISTS fork_storage (
            run_id TEXT, address TEXT, slot TEXT, before_value TEXT, after_value TEXT,
            PRIMARY KEY (run_id, address, slot))""")
        if not db.execute(
            "SELECT 1 FROM fork_runs WHERE run_id = ?", [digest]
        ).fetchone():
            db.execute(
                "INSERT INTO fork_runs VALUES (?,?,?,?,?,?,?,?,?,?)",
                [digest, str(chain), *heads],
            )
            if accounts:
                db.executemany(
                    "INSERT INTO fork_accounts VALUES (?,?,?,?,?,?,?,?,?)", accounts
                )
            if slots:
                db.executemany("INSERT INTO fork_storage VALUES (?,?,?,?,?)", slots)
        if event is not None:
            db.execute("""CREATE TABLE IF NOT EXISTS fork_events (
                session_id TEXT, seq BIGINT, observed_ns BIGINT, run_id TEXT,
                PRIMARY KEY (session_id, seq))""")
            db.execute("INSERT INTO fork_events VALUES (?,?,?,?)", [*event, digest])
        store._commit()
    except Exception:
        store._rollback()
        raise
    return digest


def notification(msg, subscription):
    return (
        subscription is not None
        and msg.get("jsonrpc") == "2.0"
        and msg.get("method") == "eth_subscription"
        and msg["params"]["subscription"] == subscription
    )


def ws_call(ws, method, params, subscription=None):
    ws.send(json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
    deadline = time.monotonic() + 30
    pending = False
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(f"{method} timed out")
        msg = json.loads(ws.recv(timeout=remaining))
        if not notification(msg, subscription):
            return result(msg, method), pending
        # A block may have arrived after the server sampled the branches.
        pending = True


def watch(store, url, before, after, refresh):
    """Yield committed transitions. Notifications trigger a fresh atomic branch comparison."""
    try:
        from websockets.exceptions import ConnectionClosed, WebSocketException
        from websockets.sync.client import connect
    except ImportError as exc:
        raise RuntimeError(
            "watch mode requires pip install 'websockets>=15,<17'"
        ) from exc

    endpoint = urlsplit(url)
    if endpoint.scheme not in ("http", "https") or not endpoint.hostname:
        raise ValueError("expected an HTTP or HTTPS fork RPC URL")
    ws_url = endpoint._replace(
        scheme="wss" if endpoint.scheme == "https" else "ws"
    ).geturl()
    session = uuid.uuid4().hex
    seq = 0
    previous = None
    chain = None
    delay = 1
    while True:
        try:
            with connect(
                ws_url, max_size=idx.MAX_FRAME_BYTES, proxy=None, close_timeout=2
            ) as ws:
                raw_chain, _ = ws_call(ws, "eth_chainId", [])
                current = idx._require_hex_u256(raw_chain, "chainId")[1]
                check_chain(store, current)
                if chain is not None and current != chain:
                    raise ValueError("fork chain changed during reconnect")
                chain = current
                subscription, _ = ws_call(ws, "eth_subscribe", ["newHeads"])
                if not isinstance(subscription, str) or not subscription:
                    raise ValueError("invalid newHeads subscription ID")
                while True:
                    diff, pending = ws_call(
                        ws, "ethrex_branchDiff", [before, after], subscription
                    )
                    observed = time.time_ns()
                    raw_chain, more = ws_call(ws, "eth_chainId", [], subscription)
                    if idx._require_hex_u256(raw_chain, "chainId")[1] != chain:
                        raise ValueError("fork chain changed during capture")
                    pending = pending or more
                    digest = save_diff(
                        store,
                        chain,
                        before,
                        after,
                        diff,
                        previous=previous,
                        event=(session, seq, observed),
                    )
                    delay = 1
                    if digest != previous:
                        previous = digest
                        seq += 1
                        yield {
                            "session_id": session,
                            "seq": seq - 1,
                            "observed_ns": observed,
                            "run_id": digest,
                            "before": diff["beforeBranch"],
                            "after": diff["afterBranch"],
                            "accounts": diff["accountCount"],
                            "slots": diff["storageSlotCount"],
                        }
                    if not pending:
                        try:
                            msg = json.loads(ws.recv(timeout=refresh))
                        except TimeoutError:
                            continue
                        if not notification(msg, subscription):
                            raise ValueError("unexpected WebSocket notification")
        except (ConnectionClosed, OSError) as exc:
            print(f"fork disconnected ({exc}), retrying in {delay}s", file=sys.stderr)
            time.sleep(delay)
            delay = min(delay * 2, 30)
        except WebSocketException as exc:
            raise ValueError(f"fork subscription failed: {exc}") from exc


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before")
    parser.add_argument("after")
    parser.add_argument("--rpc", default="http://127.0.0.1:8545")
    parser.add_argument("--db", required=True)
    parser.add_argument("--backend", choices=["sqlite", "duckdb"], default="sqlite")
    parser.add_argument(
        "--watch", action="store_true", help="emit branch changes as NDJSON"
    )
    parser.add_argument(
        "--refresh",
        type=float,
        default=5,
        help="idle refresh interval in seconds (default 5)",
    )
    args = parser.parse_args()
    if not math.isfinite(args.refresh) or args.refresh <= 0:
        parser.error("--refresh must be positive and finite")
    try:
        with closing(idx.AnalyticsStore(args.db, args.backend)) as store:
            if args.watch:
                with closing(
                    watch(store, args.rpc, args.before, args.after, args.refresh)
                ) as events:
                    for event in events:
                        print(json.dumps(event), flush=True)
            else:
                print(capture(store, args.rpc, args.before, args.after))
    except KeyboardInterrupt:
        return
    except (
        OSError,
        ValueError,
        RuntimeError,
        KeyError,
        TypeError,
        AttributeError,
    ) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()

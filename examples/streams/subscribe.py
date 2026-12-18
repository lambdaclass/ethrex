#!/usr/bin/env python3
"""Minimal stdlib-only consumer for Ethrex Streams NDJSON Unix domain sockets.

Usage:
    python3 examples/streams/subscribe.py --socket /tmp/ethrex-stream.sock
    python3 examples/streams/subscribe.py --socket /tmp/ethrex-stream.sock --from-block 100
"""

from __future__ import annotations

import argparse
import json
import socket
import sys
from typing import Any


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Subscribe to live canonical blocks, logs, receipts, state diffs, and reorgs from ethrex."
    )
    parser.add_argument(
        "--socket",
        required=True,
        help="Path to the Ethrex Streams Unix domain socket (e.g. /var/lib/ethrex/mainnet/ethrex-stream.sock).",
    )
    parser.add_argument(
        "--from-block",
        type=int,
        default=None,
        help="Optional block number to replay from the in-memory ring buffer before streaming live events.",
    )
    parser.add_argument(
        "--no-receipts",
        action="store_true",
        help="Omit per-transaction receipt summaries from streamed blocks.",
    )
    parser.add_argument(
        "--no-logs",
        action="store_true",
        help="Omit flattened event logs from streamed blocks.",
    )
    parser.add_argument(
        "--no-state-diffs",
        action="store_true",
        help="Omit post-execution AccountUpdate state diffs from streamed blocks.",
    )
    return parser.parse_args()


def summarize_block(block: dict[str, Any]) -> str:
    receipts = block.get("receipts")
    logs = block.get("logs")
    diffs = block.get("stateDiffs")
    parts = [
        f"#{block['number']}",
        f"hash={block['hash'][:14]}..",
        f"txs={block['transactionCount']}",
        f"gas={block['gasUsed']}",
    ]
    if receipts is not None:
        parts.append(f"receipts={len(receipts)}")
    if logs is not None:
        parts.append(f"logs={len(logs)}")
    if diffs is not None:
        parts.append(f"stateDiffs={len(diffs)}")
    elif "stateDiffs" in block:
        parts.append("stateDiffs=null")
    return " ".join(parts)


def main() -> int:
    args = parse_args()
    handshake: dict[str, Any] = {
        "type": "subscribe",
        "includeReceipts": not args.no_receipts,
        "includeLogs": not args.no_logs,
        "includeStateDiffs": not args.no_state_diffs,
    }
    if args.from_block is not None:
        handshake["fromBlock"] = args.from_block

    last_seq: int | None = None
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.connect(args.socket)
        sock.sendall((json.dumps(handshake) + "\n").encode("utf-8"))

        with sock.makefile("r", encoding="utf-8", newline="\n") as reader:
            for raw_line in reader:
                if not raw_line.endswith("\n"):
                    print(
                        "[ERROR] truncated unterminated frame before EOF; discard and resync",
                        file=sys.stderr,
                        flush=True,
                    )
                    return 1
                line = raw_line[:-1].strip()
                if not line:
                    continue
                try:
                    msg = json.loads(line)
                except json.JSONDecodeError as exc:
                    print(
                        f"[ERROR] malformed JSON frame: {exc}",
                        file=sys.stderr,
                        flush=True,
                    )
                    return 1
                msg_type = msg.get("type")

                if msg_type == "subscribed":
                    print(
                        f"[subscribed] version=v{msg['version']} "
                        f"subscriberId={msg['subscriberId']} "
                        f"chainId={msg['chainId']} head={msg['headBlockNumber']} "
                        f"replayed={msg['replayedEvents']} bufferBlocks={msg['bufferBlocks']}",
                        flush=True,
                    )
                elif msg_type in ("chain_committed", "chain_reorged"):
                    seq = int(msg["seq"])
                    if last_seq is not None and seq != last_seq + 1:
                        print(
                            f"[ERROR] sequence gap detected: expected seq={last_seq + 1}, got seq={seq}",
                            file=sys.stderr,
                            flush=True,
                        )
                        return 3
                    last_seq = seq
                    if msg_type == "chain_committed":
                        for blk in msg["blocks"]:
                            print(f"[commit seq={seq}] {summarize_block(blk)}", flush=True)
                    else:
                        print(
                            f"[REORG seq={seq}] commonAncestor=#{msg['commonAncestorNumber']} "
                            f"({msg['commonAncestorHash'][:14]}..) "
                            f"reverted={len(msg['reverted'])} committed={len(msg['committed'])}",
                            flush=True,
                        )
                        for blk in msg["reverted"]:
                            print(f"  <- revert {summarize_block(blk)}", flush=True)
                        for blk in msg["committed"]:
                            print(f"  -> commit {summarize_block(blk)}", flush=True)
                elif msg_type == "lagged":
                    print(f"[LAGGED] {msg['reason']}", file=sys.stderr, flush=True)
                    return 2
                elif msg_type == "error":
                    print(
                        f"[ERROR code={msg['code']}] {msg['message']}",
                        file=sys.stderr,
                        flush=True,
                    )
                    return 1
                else:
                    print(f"[event] {line}", flush=True)

    print("[ERROR] stream socket closed unexpectedly (EOF)", file=sys.stderr, flush=True)
    return 1


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except KeyboardInterrupt:
        raise SystemExit(0)

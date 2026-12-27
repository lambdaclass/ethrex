#!/usr/bin/env python3
"""Deterministic end-to-end test suite for Ethrex Streams -> DuckDB / SQLite / Parquet indexer.

Uses a real local AF_UNIX mock server emitting exact Ethrex Streams NDJSON v1 frames
(matching PR #8029 `crates/networking/rpc/streams.rs`) with zero external pip dependencies.
If `duckdb` is installed in the Python environment, also runs real DuckDB + Parquet tests.
"""

from __future__ import annotations

import json
import os
import socket
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any, Callable

import indexer as idx


def _h32(seed: int) -> str:
    return f"0x{seed:064x}"


def _addr(seed: int) -> str:
    return f"0x{seed:040x}"


def _topic_addr(addr: str) -> str:
    raw = addr[2:].lower().rjust(40, "0")
    return "0x" + ("0" * 24) + raw


def _u256_data(amount: int) -> str:
    return f"0x{amount:064x}"


def make_block(
    number: int,
    block_hash: str,
    parent_hash: str,
    *,
    timestamp: int | None = None,
    gas_used: int = 120_000,
    base_fee: int | None = 1_000_000_000,
    tx_specs: list[dict[str, Any]] | None = None,
    logs: list[dict[str, Any]] | None = None,
    state_diffs: list[dict[str, Any]] | None = None,
    state_diffs_null: bool = False,
) -> dict[str, Any]:
    tx_specs = tx_specs or []
    tx_hashes = [t["hash"] for t in tx_specs]
    receipts = []
    cum_gas = 0
    for i, t in enumerate(tx_specs):
        cum_gas += t["gas_used"]
        receipts.append(
            {
                "txIndex": i,
                "txHash": t["hash"],
                "succeeded": t.get("succeeded", True),
                "cumulativeGasUsed": cum_gas,
                "logCount": t.get("log_count", 0),
            }
        )
    blk: dict[str, Any] = {
        "number": number,
        "hash": block_hash,
        "parentHash": parent_hash,
        "stateRoot": _h32(0x1000 + number),
        "receiptsRoot": _h32(0x2000 + number),
        "timestamp": timestamp if timestamp is not None else 1_730_000_000 + number * 12,
        "gasLimit": 30_000_000,
        "gasUsed": gas_used,
        "coinbase": _addr(0xC01B),
        "transactionCount": len(tx_hashes),
        "transactionHashes": tx_hashes,
        "receipts": receipts,
        "logs": logs or [],
    }
    if base_fee is not None:
        blk["baseFeePerGas"] = base_fee
    if state_diffs_null:
        blk["stateDiffs"] = None
    else:
        blk["stateDiffs"] = state_diffs if state_diffs is not None else []
    return blk


class MockUnixStreamServer:
    """Real AF_UNIX mock server speaking Ethrex Streams NDJSON v1."""

    def __init__(
        self,
        socket_path: str,
        session_handlers: list[Callable[[socket.socket, dict[str, Any]], None]],
    ) -> None:
        self.socket_path = socket_path
        self._handlers = list(session_handlers)
        self.handshakes: list[dict[str, Any]] = []
        self.errors: list[BaseException] = []
        self._stop = threading.Event()
        self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        if os.path.exists(socket_path):
            os.unlink(socket_path)
        self._sock.bind(socket_path)
        self._sock.listen(8)
        self._sock.settimeout(0.2)
        self._thread = threading.Thread(target=self._serve, daemon=True)

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._stop.set()
        self._thread.join(timeout=5.0)
        self._sock.close()
        if os.path.exists(self.socket_path):
            os.unlink(self.socket_path)

    def __enter__(self) -> "MockUnixStreamServer":
        self.start()
        return self

    def __exit__(self, *_exc: Any) -> None:
        self.stop()

    def _serve(self) -> None:
        idx_session = 0
        while not self._stop.is_set() and idx_session < len(self._handlers):
            try:
                conn, _ = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with conn:
                conn.settimeout(5.0)
                try:
                    raw = b""
                    while b"\n" not in raw:
                        chunk = conn.recv(4096)
                        if not chunk:
                            break
                        raw += chunk
                    if not raw:
                        continue
                    req = json.loads(raw.split(b"\n", 1)[0].decode("utf-8"))
                    self.handshakes.append(req)
                    handler = self._handlers[idx_session]
                    idx_session += 1
                    handler(conn, req)
                except BaseException as exc:  # noqa: BLE001
                    self.errors.append(exc)


def _send_json(conn: socket.socket, obj: dict[str, Any]) -> None:
    conn.sendall((json.dumps(obj) + "\n").encode("utf-8"))


class TestEthrexStreamDuckDbIndexer(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="ethrex_streams_test_")
        self.tmpdir = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _sock_path(self, name: str = "stream.sock") -> str:
        return str(self.tmpdir / name)

    def test_e2e_commits_erc20_vs_erc721_state_diffs_and_sql_analytics(self) -> None:
        usdc = _addr(0xA0B8)
        nft = _addr(0x721)
        alice = _addr(0xA11CE)
        bob = _addr(0xB0B)
        carol = _addr(0xCA01)
        huge_amount = 250_000_000_000_000_000_000_000  # > u64::MAX!
        small_amount = 42_000_000

        b100 = make_block(
            100,
            _h32(100),
            _h32(99),
            gas_used=110_000,
            base_fee=None,  # pre-EIP-1559 block
            tx_specs=[
                {"hash": _h32(0xAA01), "gas_used": 60_000, "succeeded": True, "log_count": 3},
                {"hash": _h32(0xAA02), "gas_used": 50_000, "succeeded": False, "log_count": 0},
            ],
            logs=[
                # Valid ERC-20 Transfer with > u64::MAX value
                {
                    "txIndex": 0,
                    "txHash": _h32(0xAA01),
                    "logIndex": 0,
                    "address": usdc,
                    "topics": [
                        idx.ERC20_TRANSFER_TOPIC0,
                        _topic_addr(alice),
                        _topic_addr(bob),
                    ],
                    "data": _u256_data(huge_amount),
                },
                # ERC-721 Transfer (4 topics -> MUST NOT be decoded as ERC-20!)
                {
                    "txIndex": 0,
                    "txHash": _h32(0xAA01),
                    "logIndex": 1,
                    "address": nft,
                    "topics": [
                        idx.ERC20_TRANSFER_TOPIC0,
                        _topic_addr(alice),
                        _topic_addr(bob),
                        _u256_data(777),
                    ],
                    "data": "0x",
                },
                # Non-zero upper 12 bytes in indexed topic1 -> MUST NOT decode as ERC-20!
                {
                    "txIndex": 0,
                    "txHash": _h32(0xAA01),
                    "logIndex": 2,
                    "address": usdc,
                    "topics": [
                        idx.ERC20_TRANSFER_TOPIC0,
                        "0x" + ("11" * 12) + alice[2:],
                        _topic_addr(carol),
                    ],
                    "data": _u256_data(123),
                },
            ],
            state_diffs=[
                {
                    "address": alice,
                    "removed": False,
                    "removedStorage": False,
                    "nonce": 7,
                    "balance": hex(5 * 10**18),
                    "codeHash": _h32(0xC0DE1),
                    "code": "0x6080604052",
                    "storage": {
                        _h32(1): "0x2a",
                        _h32(2): hex(huge_amount),
                    },
                },
                {
                    "address": bob,
                    "removed": True,
                    "removedStorage": True,
                    "storage": {},
                },
            ],
        )
        b101 = make_block(
            101,
            _h32(101),
            _h32(100),
            gas_used=21_000,
            base_fee=15_000_000_000,
            tx_specs=[
                {"hash": _h32(0xBB01), "gas_used": 21_000, "succeeded": True, "log_count": 1},
            ],
            logs=[
                {
                    "txIndex": 0,
                    "txHash": _h32(0xBB01),
                    "logIndex": 0,
                    "address": usdc,
                    "topics": [
                        idx.ERC20_TRANSFER_TOPIC0,
                        _topic_addr(bob),
                        _topic_addr(carol),
                    ],
                    "data": _u256_data(small_amount),
                }
            ],
            state_diffs_null=True,  # explicitly null (unavailable/evicted)
        )

        def session_1(conn: socket.socket, _req: dict[str, Any]) -> None:
            _send_json(
                conn,
                {
                    "type": "subscribed",
                    "version": 1,
                    "chainId": 1,
                    "subscriberId": 1,
                    "headBlockNumber": 99,
                    "bufferBlocks": 256,
                    "replayedEvents": 0,
                },
            )
            _send_json(conn, {"type": "chain_committed", "seq": 1, "blocks": [b100, b101]})

        sock_path = self._sock_path()
        db_path = str(self.tmpdir / "analytics.sqlite")
        with MockUnixStreamServer(sock_path, [session_1]) as srv:
            store = idx.AnalyticsStore(db_path, backend="sqlite")
            try:
                cfg = idx.IndexerConfig(
                    socket_path=sock_path,
                    db_path=db_path,
                    backend="sqlite",
                    max_events=1,
                    quiet=True,
                )
                runner = idx.EthrexStreamIndexer(cfg, store)
                stats = runner.run()
                self.assertEqual(stats.committed_events, 1)
                self.assertEqual(stats.blocks_indexed, 2)
                self.assertEqual(srv.errors, [])

                # Verify exact #8029 handshake schema (no unknown fields!)
                self.assertEqual(
                    srv.handshakes[0],
                    {
                        "type": "subscribe",
                        "includeReceipts": True,
                        "includeLogs": True,
                        "includeStateDiffs": True,
                    },
                )

                # Verify blocks table (including base_fee_per_gas NULL vs non-NULL and state_diffs_available)
                blocks = store.execute_query(
                    "SELECT block_number, base_fee_per_gas, state_diffs_available "
                    "FROM blocks ORDER BY block_number"
                )
                self.assertEqual(blocks, [(100, None, 1), (101, 15_000_000_000, 0)])

                # Verify per-tx gas_used deltas and receipt succeeded flags
                txs = store.execute_query(
                    "SELECT block_number, tx_index, succeeded, cumulative_gas_used, gas_used "
                    "FROM transactions ORDER BY block_number, tx_index"
                )
                self.assertEqual(
                    txs,
                    [
                        (100, 0, 1, 60_000, 60_000),
                        (100, 1, 0, 110_000, 50_000),
                        (101, 0, 1, 21_000, 21_000),
                    ],
                )

                # All 4 logs stored, ONLY 2 strict ERC-20 transfers decoded (ERC-721 & dirty-upper rejected!)
                log_cnt = store.execute_query("SELECT COUNT(*) FROM logs")[0][0]
                self.assertEqual(log_cnt, 4)
                transfers = store.execute_query(
                    "SELECT block_number, token_address, from_address, to_address, amount_dec "
                    "FROM erc20_transfers ORDER BY block_number, log_index"
                )
                self.assertEqual(
                    transfers,
                    [
                        (100, usdc, alice, bob, str(huge_amount)),
                        (101, usdc, bob, carol, str(small_amount)),
                    ],
                )

                # Exact state diffs + bytecode length + storage diffs
                sdiffs = store.execute_query(
                    "SELECT address, removed, nonce, balance_dec, code_bytes_len, storage_writes_count "
                    "FROM state_diffs ORDER BY diff_index"
                )
                self.assertEqual(
                    sdiffs,
                    [
                        (alice, 0, 7, str(5 * 10**18), 5, 2),
                        (bob, 1, None, None, None, 0),
                    ],
                )
                st_diffs = store.execute_query(
                    "SELECT address, slot, value_dec FROM storage_diffs ORDER BY slot"
                )
                self.assertEqual(
                    st_diffs,
                    [
                        (alice, _h32(1), "42"),
                        (alice, _h32(2), str(huge_amount)),
                    ],
                )
            finally:
                store.close()

    def test_atomic_reorg_rollback_replacement_and_shortening_reorg(self) -> None:
        token = _addr(0xDA1)
        alice = _addr(0xA1)
        bob = _addr(0xB2)
        dave = _addr(0xD4)

        b100 = make_block(
            100,
            _h32(100),
            _h32(99),
            tx_specs=[{"hash": _h32(0x1001), "gas_used": 21_000, "log_count": 1}],
            logs=[
                {
                    "txIndex": 0,
                    "txHash": _h32(0x1001),
                    "logIndex": 0,
                    "address": token,
                    "topics": [idx.ERC20_TRANSFER_TOPIC0, _topic_addr(alice), _topic_addr(bob)],
                    "data": _u256_data(100),
                }
            ],
            state_diffs=[
                {
                    "address": alice,
                    "removed": False,
                    "removedStorage": False,
                    "nonce": 1,
                    "balance": hex(10 * 10**18),
                    "codeHash": _h32(0xC5),
                    "storage": {_h32(1): "0x64"},
                }
            ],
        )
        b101 = make_block(101, _h32(101), _h32(100))
        # Fork A blocks 102 and 103 (will be REVERTED!)
        b102_a = make_block(
            102,
            _h32(0xA102),
            _h32(101),
            tx_specs=[{"hash": _h32(0xA1021), "gas_used": 30_000, "log_count": 1}],
            logs=[
                {
                    "txIndex": 0,
                    "txHash": _h32(0xA1021),
                    "logIndex": 0,
                    "address": token,
                    "topics": [idx.ERC20_TRANSFER_TOPIC0, _topic_addr(alice), _topic_addr(bob)],
                    "data": _u256_data(999_999),
                }
            ],
            state_diffs=[
                {
                    "address": bob,
                    "removed": False,
                    "removedStorage": False,
                    "nonce": 99,
                    "balance": hex(999 * 10**18),
                    "codeHash": _h32(0xC5),
                    "storage": {_h32(9): "0xdead"},
                }
            ],
        )
        b103_a = make_block(103, _h32(0xA103), _h32(0xA102))

        # Fork B replacement blocks 102', 103', 104'
        b102_b = make_block(
            102,
            _h32(0xB102),
            _h32(101),
            tx_specs=[{"hash": _h32(0xB1021), "gas_used": 25_000, "log_count": 1}],
            logs=[
                {
                    "txIndex": 0,
                    "txHash": _h32(0xB1021),
                    "logIndex": 0,
                    "address": token,
                    "topics": [idx.ERC20_TRANSFER_TOPIC0, _topic_addr(alice), _topic_addr(dave)],
                    "data": _u256_data(250),
                }
            ],
            state_diffs=[
                {
                    "address": dave,
                    "removed": False,
                    "removedStorage": False,
                    "nonce": 2,
                    "balance": hex(2 * 10**18),
                    "codeHash": _h32(0xC5),
                    "storage": {_h32(9): "0x2a"},
                }
            ],
        )
        b103_b = make_block(103, _h32(0xB103), _h32(0xB102))
        b104_b = make_block(
            104,
            _h32(0xB104),
            _h32(0xB103),
            tx_specs=[{"hash": _h32(0xB1041), "gas_used": 25_000, "log_count": 1}],
            logs=[
                {
                    "txIndex": 0,
                    "txHash": _h32(0xB1041),
                    "logIndex": 0,
                    "address": token,
                    "topics": [idx.ERC20_TRANSFER_TOPIC0, _topic_addr(dave), _topic_addr(alice)],
                    "data": _u256_data(500),
                }
            ],
        )

        def session(conn: socket.socket, _req: dict[str, Any]) -> None:
            _send_json(
                conn,
                {
                    "type": "subscribed",
                    "version": 1,
                    "chainId": 1,
                    "subscriberId": 1,
                    "headBlockNumber": 99,
                    "bufferBlocks": 256,
                    "replayedEvents": 0,
                },
            )
            _send_json(
                conn,
                {"type": "chain_committed", "seq": 1, "blocks": [b100, b101, b102_a, b103_a]},
            )
            _send_json(
                conn,
                {
                    "type": "chain_reorged",
                    "seq": 2,
                    "commonAncestorNumber": 101,
                    "commonAncestorHash": _h32(101),
                    "reverted": [b103_a, b102_a],  # descending!
                    "committed": [b102_b, b103_b, b104_b],  # ascending!
                },
            )
            # Shortening reorg: revert 104' with empty committed list -> tip becomes 103'!
            _send_json(
                conn,
                {
                    "type": "chain_reorged",
                    "seq": 3,
                    "commonAncestorNumber": 103,
                    "commonAncestorHash": _h32(0xB103),
                    "reverted": [b104_b],
                    "committed": [],
                },
            )

        sock_path = self._sock_path("reorg.sock")
        db_path = str(self.tmpdir / "reorg.sqlite")
        with MockUnixStreamServer(sock_path, [session]) as srv:
            store = idx.AnalyticsStore(db_path, backend="sqlite")
            try:
                cfg = idx.IndexerConfig(
                    socket_path=sock_path,
                    db_path=db_path,
                    backend="sqlite",
                    max_events=3,
                    quiet=True,
                )
                stats = idx.EthrexStreamIndexer(cfg, store).run()
                self.assertEqual(srv.errors, [])
                self.assertEqual(stats.committed_events, 1)
                self.assertEqual(stats.reorg_events, 2)
                self.assertEqual(stats.blocks_reverted, 3)

                # Canonical blocks MUST be exactly 100, 101, 102_b, 103_b (zero fork A, zero 104_b!)
                rows = store.execute_query(
                    "SELECT block_number, block_hash FROM blocks ORDER BY block_number"
                )
                self.assertEqual(
                    rows,
                    [
                        (100, _h32(100)),
                        (101, _h32(101)),
                        (102, _h32(0xB102)),
                        (103, _h32(0xB103)),
                    ],
                )
                self.assertEqual(store.get_head(), (103, _h32(0xB103)))

                # Post-reorg ERC-20 total MUST exclude 999_999 (reverted 102_a) AND 500 (reverted 104_b)!
                total_vol = store.execute_query(
                    "SELECT SUM(CAST(amount_dec AS INTEGER)) FROM erc20_transfers"
                )[0][0]
                self.assertEqual(total_vol, 100 + 250)

                # Zero reverted fork-A state/storage diffs remain!
                self.assertEqual(
                    store.execute_query(
                        "SELECT address, value_dec FROM storage_diffs WHERE slot = ?",
                        [_h32(9)],
                    ),
                    [(dave, "42")],
                )
                self.assertEqual(
                    store.execute_query(
                        "SELECT COUNT(*) FROM state_diffs WHERE address = ?", [bob]
                    )[0][0],
                    0,
                )

                # Both reorgs recorded permanently in reorg_history!
                reorgs = store.execute_query(
                    "SELECT seq, common_ancestor_number, reverted_count, committed_count "
                    "FROM reorg_history ORDER BY seq"
                )
                self.assertEqual(reorgs, [(2, 101, 2, 3), (3, 103, 1, 0)])
            finally:
                store.close()

    def test_lagged_reconnect_and_restart_from_block_cursor(self) -> None:
        b200 = make_block(200, _h32(200), _h32(199))
        b201 = make_block(201, _h32(201), _h32(200))
        b202 = make_block(202, _h32(202), _h32(201))
        b203 = make_block(203, _h32(203), _h32(202))

        def session_1(conn: socket.socket, _req: dict[str, Any]) -> None:
            _send_json(
                conn,
                {
                    "type": "subscribed",
                    "version": 1,
                    "chainId": 1,
                    "subscriberId": 1,
                    "headBlockNumber": 199,
                    "bufferBlocks": 256,
                    "replayedEvents": 0,
                },
            )
            _send_json(conn, {"type": "chain_committed", "seq": 10, "blocks": [b200]})
            _send_json(
                conn,
                {
                    "type": "lagged",
                    "reason": "subscriber fell behind bounded event queue",
                    "headBlockNumber": 202,
                },
            )

        def session_2(conn: socket.socket, _req: dict[str, Any]) -> None:
            _send_json(
                conn,
                {
                    "type": "subscribed",
                    "version": 1,
                    "chainId": 1,
                    "subscriberId": 2,
                    "headBlockNumber": 202,
                    "bufferBlocks": 256,
                    "replayedEvents": 1,
                },
            )
            # Replay overlapping b200 (idempotent skip!) + new b201, b202
            _send_json(
                conn,
                {"type": "chain_committed", "seq": 1, "blocks": [b200, b201, b202]},
            )

        def session_3(conn: socket.socket, _req: dict[str, Any]) -> None:
            _send_json(
                conn,
                {
                    "type": "subscribed",
                    "version": 1,
                    "chainId": 1,
                    "subscriberId": 3,
                    "headBlockNumber": 203,
                    "bufferBlocks": 256,
                    "replayedEvents": 1,
                },
            )
            _send_json(conn, {"type": "chain_committed", "seq": 1, "blocks": [b203]})

        sock_path = self._sock_path("lag.sock")
        db_path = str(self.tmpdir / "lag.sqlite")
        with MockUnixStreamServer(sock_path, [session_1, session_2, session_3]) as srv:
            # First process run: commits 200 -> lagged -> auto-reconnects with fromBlock=200 -> 201, 202
            store1 = idx.AnalyticsStore(db_path, backend="sqlite")
            try:
                cfg1 = idx.IndexerConfig(
                    socket_path=sock_path,
                    db_path=db_path,
                    backend="sqlite",
                    reconnect_base_ms=20,
                    reconnect_max_ms=50,
                    max_reconnects=5,
                    max_events=2,
                    quiet=True,
                )
                stats1 = idx.EthrexStreamIndexer(cfg1, store1).run()
                self.assertEqual(stats1.lagged_events, 1)
                self.assertEqual(stats1.reconnects, 1)
                self.assertEqual(store1.get_head(), (202, _h32(202)))
            finally:
                store1.close()

            # Second process run reopening disk DB: MUST automatically request fromBlock=202!
            store2 = idx.AnalyticsStore(db_path, backend="sqlite")
            try:
                cfg2 = idx.IndexerConfig(
                    socket_path=sock_path,
                    db_path=db_path,
                    backend="sqlite",
                    max_events=1,
                    quiet=True,
                )
                idx.EthrexStreamIndexer(cfg2, store2).run()
                self.assertEqual(store2.get_head(), (203, _h32(203)))
                nums = [
                    r[0]
                    for r in store2.execute_query(
                        "SELECT block_number FROM blocks ORDER BY block_number"
                    )
                ]
                self.assertEqual(nums, [200, 201, 202, 203])
            finally:
                store2.close()

            self.assertEqual(srv.errors, [])
            self.assertNotIn("fromBlock", srv.handshakes[0])
            # Hash-aware 1-block overlap resume requests head (200), then head (202)!
            self.assertEqual(srv.handshakes[1]["fromBlock"], 200)
            self.assertEqual(srv.handshakes[2]["fromBlock"], 202)

    def test_from_block_out_of_range_fail_vs_live_gap_audit(self) -> None:
        b10 = make_block(10, _h32(10), _h32(9))
        b500 = make_block(500, _h32(500), _h32(499))

        def s_fail(conn: socket.socket, _req: dict[str, Any]) -> None:
            _send_json(
                conn,
                {
                    "type": "error",
                    "code": "from_block_out_of_range",
                    "message": "requested fromBlock 11 is outside retained replay buffer",
                    "earliestBufferedBlock": 400,
                    "headBlockNumber": 499,
                },
            )

        def s_live(conn: socket.socket, _req: dict[str, Any]) -> None:
            _send_json(
                conn,
                {
                    "type": "subscribed",
                    "version": 1,
                    "chainId": 1,
                    "subscriberId": 9,
                    "headBlockNumber": 499,
                    "bufferBlocks": 100,
                    "replayedEvents": 0,
                },
            )
            _send_json(conn, {"type": "chain_committed", "seq": 1, "blocks": [b500]})

        sock_path = self._sock_path("gap.sock")
        db_path = str(self.tmpdir / "gap.sqlite")
        store = idx.AnalyticsStore(db_path, backend="sqlite")
        try:
            store.ensure_chain_id(1)
            store.apply_chain_committed(1, [b10])

            # Default on_gap="fail" MUST fail closed!
            with MockUnixStreamServer(sock_path, [s_fail]) as srv:
                cfg_fail = idx.IndexerConfig(
                    socket_path=sock_path,
                    db_path=db_path,
                    backend="sqlite",
                    on_gap="fail",
                    max_reconnects=1,
                    quiet=True,
                )
                with self.assertRaises(idx.OutOfRangeGapError):
                    idx.EthrexStreamIndexer(cfg_fail, store).run()
                self.assertEqual(srv.handshakes[0]["fromBlock"], 10)
                self.assertEqual(store.get_head(), (10, _h32(10)))

            # Explicit on_gap="live" records stream_gaps row and resumes live cleanly!
            with MockUnixStreamServer(sock_path, [s_fail, s_live]) as srv:
                cfg_live = idx.IndexerConfig(
                    socket_path=sock_path,
                    db_path=db_path,
                    backend="sqlite",
                    on_gap="live",
                    max_events=1,
                    max_reconnects=2,
                    quiet=True,
                )
                idx.EthrexStreamIndexer(cfg_live, store).run()
                self.assertEqual(srv.handshakes[0]["fromBlock"], 10)
                self.assertNotIn("fromBlock", srv.handshakes[1])
                self.assertEqual(store.get_head(), (500, _h32(500)))
                gaps = store.execute_query(
                    "SELECT previous_head_number, earliest_buffered_block, server_head_number "
                    "FROM stream_gaps"
                )
                self.assertEqual(gaps, [(10, 400, 499)])
        finally:
            store.close()

    def test_security_and_protocol_fail_closed_checks(self) -> None:
        db_path = str(self.tmpdir / "sec.sqlite")
        store = idx.AnalyticsStore(db_path, backend="sqlite")
        try:
            store.ensure_chain_id(1)
            # 1. Chain ID mismatch MUST fail closed.
            with self.assertRaises(idx.ChainMismatchError):
                store.ensure_chain_id(17000)

            b1 = make_block(1, _h32(1), _h32(0))
            b2 = make_block(2, _h32(2), _h32(1))
            b2_evil = make_block(2, _h32(0xBAD2), _h32(1))
            b5_gap = make_block(5, _h32(5), _h32(4))

            store.apply_chain_committed(1, [b1, b2])

            # 2. Conflicting hash on chain_committed (without chain_reorged) MUST fail closed & leave DB intact.
            with self.assertRaises(idx.StreamProtocolError):
                store.apply_chain_committed(2, [b2_evil])
            self.assertEqual(store.get_head(), (2, _h32(2)))

            # 3. Unexpected block number gap without allow_gap MUST fail closed.
            with self.assertRaises(idx.StreamProtocolError):
                store.apply_chain_committed(3, [b5_gap])
            self.assertEqual(store.get_head(), (2, _h32(2)))

            # 4. Unterminated trailing frame on EOF + sequence gap both trigger clean reconnect!
            b3 = make_block(3, _h32(3), _h32(2))
            b4 = make_block(4, _h32(4), _h32(3))

            def s_truncated(conn: socket.socket, _req: dict[str, Any]) -> None:
                _send_json(
                    conn,
                    {
                        "type": "subscribed",
                        "version": 1,
                        "chainId": 1,
                        "subscriberId": 1,
                        "headBlockNumber": 4,
                        "bufferBlocks": 256,
                        "replayedEvents": 1,
                    },
                )
                # Send truncated unterminated JSON without '\n' and close socket!
                conn.sendall(b'{"type":"chain_committed","seq":1,"blocks":[')

            def s_seq_gap(conn: socket.socket, _req: dict[str, Any]) -> None:
                _send_json(
                    conn,
                    {
                        "type": "subscribed",
                        "version": 1,
                        "chainId": 1,
                        "subscriberId": 2,
                        "headBlockNumber": 3,
                        "bufferBlocks": 256,
                        "replayedEvents": 1,
                    },
                )
                _send_json(conn, {"type": "chain_committed", "seq": 1, "blocks": [b2, b3]})
                # Skip seq=2 -> emit seq=3!
                _send_json(conn, {"type": "chain_committed", "seq": 3, "blocks": [b4]})

            def s_clean(conn: socket.socket, _req: dict[str, Any]) -> None:
                _send_json(
                    conn,
                    {
                        "type": "subscribed",
                        "version": 1,
                        "chainId": 1,
                        "subscriberId": 3,
                        "headBlockNumber": 4,
                        "bufferBlocks": 256,
                        "replayedEvents": 1,
                    },
                )
                _send_json(conn, {"type": "chain_committed", "seq": 1, "blocks": [b3, b4]})

            sock_path = self._sock_path("sec.sock")
            with MockUnixStreamServer(sock_path, [s_truncated, s_seq_gap, s_clean]) as srv:
                cfg = idx.IndexerConfig(
                    socket_path=sock_path,
                    db_path=db_path,
                    backend="sqlite",
                    reconnect_base_ms=10,
                    reconnect_max_ms=20,
                    max_reconnects=5,
                    max_events=2,
                    quiet=True,
                )
                stats = idx.EthrexStreamIndexer(cfg, store).run()
                self.assertEqual(srv.errors, [])
                self.assertEqual(stats.reconnects, 2)
                self.assertEqual(store.get_head(), (4, _h32(4)))
                self.assertEqual(srv.handshakes[2]["fromBlock"], 3)

            # 5. Bounded frame ceiling enforcement (FrameTooLargeError!)
            def s_oversized(conn: socket.socket, _req: dict[str, Any]) -> None:
                conn.sendall(b"{" + (b"x" * 2048) + b"}\n")

            sock_big = self._sock_path("big.sock")
            with MockUnixStreamServer(sock_big, [s_oversized]):
                cfg_big = idx.IndexerConfig(
                    socket_path=sock_big,
                    db_path=db_path,
                    backend="sqlite",
                    max_frame_bytes=512,
                    quiet=True,
                )
                with self.assertRaises(idx.FrameTooLargeError):
                    idx.EthrexStreamIndexer(cfg_big, store).run()
        finally:
            store.close()

    def test_parquet_exporter_atomic_write_and_reorg_rollback(self) -> None:
        """Verify ParquetExporter atomic staging, DuckDB COPY SQL, and reorg partition cleanup."""
        parquet_dir = self.tmpdir / "parquet"

        class FakeDuckDbConn:
            def __init__(self) -> None:
                self.queries: list[str] = []

            def execute(self, sql: str) -> None:
                self.queries.append(sql)
                # Extract destination path from `COPY (...) TO '<path>' (FORMAT PARQUET)`
                marker = " TO '"
                start = sql.index(marker) + len(marker)
                end = sql.index("' (FORMAT PARQUET)", start)
                dest = sql[start:end].replace("''", "'")
                Path(dest).write_bytes(b"PAR1-fake-parquet-payload-PAR1")

        fake_conn = FakeDuckDbConn()
        exporter = idx.ParquetExporter(
            str(parquet_dir),
            backend_name="duckdb",
            db_instance_id="test-db-owner-1",
            chain_id=1,
            duckdb_conn=fake_conn,
        )

        # Export blocks 10, 11, 12 across all 6 tables
        db_path = str(self.tmpdir / "pq_dummy.sqlite")
        store = idx.AnalyticsStore(db_path, backend="sqlite")
        try:
            for blk in (10, 11, 12):
                exporter.export_block(store, blk)

            for table in idx.EXPORT_TABLES:
                files = sorted(p.name for p in (parquet_dir / table).iterdir())
                self.assertEqual(
                    files,
                    [
                        "block_000000000010.parquet",
                        "block_000000000011.parquet",
                        "block_000000000012.parquet",
                    ],
                )

            # A different DB MUST be rejected when trying to claim the same parquet_dir!
            with self.assertRaises(idx.ChainMismatchError):
                idx.ParquetExporter(
                    str(parquet_dir),
                    backend_name="duckdb",
                    db_instance_id="different-db-owner-2",
                    chain_id=1,
                    duckdb_conn=fake_conn,
                )

            # Reorg rollback above commonAncestorNumber=10 MUST delete blocks 11 & 12 across ALL tables!
            removed = exporter.rollback_above(10)
            self.assertEqual(len(removed), 2 * len(idx.EXPORT_TABLES))
            for table in idx.EXPORT_TABLES:
                files = sorted(p.name for p in (parquet_dir / table).iterdir())
                self.assertEqual(files, ["block_000000000010.parquet"])

            # P1-C: Concurrent second writer on the SAME parquet_dir (even same db_instance_id!)
            # MUST fail closed via exclusive OS flock until first writer closes!
            with self.assertRaises(idx.ChainMismatchError):
                idx.ParquetExporter(
                    str(parquet_dir),
                    backend_name="duckdb",
                    db_instance_id="test-db-owner-1",
                    chain_id=1,
                    duckdb_conn=fake_conn,
                )

            # Durable parquet_outbox recovery: simulate crash during export after SQL commit!
            fail_once = {"armed": True}
            orig_export = exporter.export_block

            def flaky_export(s: idx.AnalyticsStore, bn: int) -> None:
                if fail_once["armed"]:
                    fail_once["armed"] = False
                    raise OSError("simulated disk full during parquet export")
                orig_export(s, bn)

            exporter.export_block = flaky_export  # type: ignore[method-assign]
            resolved_pq = str(parquet_dir.resolve())
            store._bind_parquet_destination(resolved_pq)
            store._bound_parquet_dir = resolved_pq
            store.parquet = exporter
            b20 = make_block(20, _h32(20), _h32(19))
            with self.assertRaises(OSError):
                store.apply_chain_committed(1, [b20])
            # SQL committed block 20 AND outbox retained the pending export!
            self.assertEqual(store.get_head(), (20, _h32(20)))
            pending = store.execute_query(
                "SELECT parquet_dir, op, block_number FROM parquet_outbox"
            )
            self.assertEqual(pending, [(resolved_pq, "export_block", 20)])
            # Reconciliation retries idempotently and produces block_000000000020.parquet!
            reconciled = store.reconcile_parquet()
            self.assertEqual(reconciled, 1)
            self.assertEqual(
                store.execute_query("SELECT COUNT(*) FROM parquet_outbox")[0][0], 0
            )
            for table in idx.EXPORT_TABLES:
                self.assertTrue((parquet_dir / table / "block_000000000020.parquet").exists())

            # P1-02 fencing check: if metadata parquet_dir is mutated to another dir, writer fails closed!
            store._begin()
            store._set_meta("parquet_dir", str((self.tmpdir / "other_dir").resolve()))
            store._commit()
            with self.assertRaises(idx.ChainMismatchError):
                store.reconcile_parquet()
        finally:
            store.close()
        # After store.close() releases the exclusive lock, a new exporter with matching owner succeeds!
        exporter2 = idx.ParquetExporter(
            str(parquet_dir),
            backend_name="duckdb",
            db_instance_id="test-db-owner-1",
            chain_id=1,
            duckdb_conn=fake_conn,
        )
        exporter2.close()

    def test_p1_a_b_atomic_replay_folding_no_resurrection_and_transient_probe(self) -> None:
        """P1-A, P1-B, P2-A, P2-B, P2-C, P2-E: Full Rust stage1 replay sequences fold atomically."""
        b99 = make_block(99, _h32(99), _h32(98))
        b100_a = make_block(100, _h32(0xA100), _h32(99))
        b100_b = make_block(100, _h32(0xB100), _h32(99))
        b101_b = make_block(101, _h32(0xB101), _h32(0xB100))
        b102_b = make_block(102, _h32(0xB102), _h32(0xB101))

        db_path = str(self.tmpdir / "p1_ab.sqlite")
        store = idx.AnalyticsStore(db_path, backend="sqlite")
        try:
            store.ensure_chain_id(1)
            store.apply_chain_committed(1, [b99, b100_a])
            store.apply_chain_reorged(2, 99, _h32(99), [b100_a], [b100_b])
            self.assertEqual(store.get_head(), (100, _h32(0xB100)))

            # P1-A: Reconnect with fromBlock=100; server replays historical [Commit(100A), Reorg(100A->100B)]!
            def s_replay_historical_reorg(conn: socket.socket, req: dict[str, Any]) -> None:
                self.assertEqual(req["fromBlock"], 100)
                _send_json(
                    conn,
                    {
                        "type": "subscribed",
                        "version": 1,
                        "chainId": 1,
                        "subscriberId": 1,
                        "headBlockNumber": 100,
                        "bufferBlocks": 256,
                        "replayedEvents": 2,
                    },
                )
                _send_json(conn, {"type": "chain_committed", "seq": 1, "blocks": [b100_a]})
                _send_json(
                    conn,
                    {
                        "type": "chain_reorged",
                        "seq": 2,
                        "commonAncestorNumber": 99,
                        "commonAncestorHash": _h32(99),
                        "reverted": [b100_a],
                        "committed": [b100_b],
                    },
                )

            sock1 = self._sock_path("p1_a.sock")
            with MockUnixStreamServer(sock1, [s_replay_historical_reorg]) as srv:
                cfg = idx.IndexerConfig(
                    socket_path=sock1,
                    db_path=db_path,
                    backend="sqlite",
                    max_events=2,
                    max_reconnects=1,
                    quiet=True,
                )
                idx.EthrexStreamIndexer(cfg, store).run()
                self.assertEqual(srv.errors, [])
                self.assertEqual(store.get_head(), (100, _h32(0xB100)))
                self.assertEqual(
                    store.execute_query("SELECT COUNT(*) FROM reorg_history")[0][0], 1
                )

            # P1-B: Commit 101B, 102B then shorten back to 100B. Reconnect with --max-events 1;
            # server replays [Commit(100B,101B,102B), Shorten(100B, [102B,101B], [])].
            # MUST NOT resurrect 101B/102B and MUST NOT duplicate reorg_history!
            store.apply_chain_committed(3, [b101_b, b102_b])
            store.apply_chain_reorged(4, 100, _h32(0xB100), [b102_b, b101_b], [])
            self.assertEqual(store.get_head(), (100, _h32(0xB100)))
            reorg_cnt_before = store.execute_query("SELECT COUNT(*) FROM reorg_history")[0][0]

            def s_replay_shorten(conn: socket.socket, req: dict[str, Any]) -> None:
                self.assertEqual(req["fromBlock"], 100)
                _send_json(
                    conn,
                    {
                        "type": "subscribed",
                        "version": 1,
                        "chainId": 1,
                        "subscriberId": 2,
                        "headBlockNumber": 100,
                        "bufferBlocks": 256,
                        "replayedEvents": 2,
                    },
                )
                _send_json(
                    conn,
                    {"type": "chain_committed", "seq": 1, "blocks": [b100_b, b101_b, b102_b]},
                )
                _send_json(
                    conn,
                    {
                        "type": "chain_reorged",
                        "seq": 2,
                        "commonAncestorNumber": 100,
                        "commonAncestorHash": _h32(0xB100),
                        "reverted": [b102_b, b101_b],
                        "committed": [],
                    },
                )

            sock2 = self._sock_path("p1_b.sock")
            with MockUnixStreamServer(sock2, [s_replay_shorten]) as srv:
                cfg2 = idx.IndexerConfig(
                    socket_path=sock2,
                    db_path=db_path,
                    backend="sqlite",
                    max_events=1,  # Even with max_events=1, replay folds atomically!
                    max_reconnects=1,
                    quiet=True,
                )
                idx.EthrexStreamIndexer(cfg2, store).run()
                self.assertEqual(srv.errors, [])
                self.assertEqual(store.get_head(), (100, _h32(0xB100)))
                self.assertIsNone(store.get_block_hash(101))
                self.assertIsNone(store.get_block_hash(102))
                self.assertEqual(
                    store.execute_query("SELECT COUNT(*) FROM reorg_history")[0][0],
                    reorg_cnt_before,
                )

            # P2-C: Transient `stream_catching_up` during shortening probe MUST preserve override!
            store.apply_chain_committed(5, [b101_b])

            def s_probe_detect(conn: socket.socket, req: dict[str, Any]) -> None:
                self.assertEqual(req["fromBlock"], 101)
                _send_json(
                    conn,
                    {
                        "type": "subscribed",
                        "version": 1,
                        "chainId": 1,
                        "subscriberId": 3,
                        "headBlockNumber": 100,
                        "bufferBlocks": 256,
                        "replayedEvents": 0,
                    },
                )

            def s_probe_transient(conn: socket.socket, req: dict[str, Any]) -> None:
                self.assertEqual(req["fromBlock"], 100)
                _send_json(
                    conn,
                    {
                        "type": "error",
                        "code": "stream_catching_up",
                        "message": "temporary busy",
                    },
                )

            def s_probe_succeed(conn: socket.socket, req: dict[str, Any]) -> None:
                # MUST STILL send preserved probe override fromBlock=100 (NOT 101)!
                self.assertEqual(req["fromBlock"], 100)
                _send_json(
                    conn,
                    {
                        "type": "subscribed",
                        "version": 1,
                        "chainId": 1,
                        "subscriberId": 4,
                        "headBlockNumber": 100,
                        "bufferBlocks": 256,
                        "replayedEvents": 2,
                    },
                )
                _send_json(
                    conn,
                    {"type": "chain_committed", "seq": 1, "blocks": [b100_b, b101_b]},
                )
                _send_json(
                    conn,
                    {
                        "type": "chain_reorged",
                        "seq": 2,
                        "commonAncestorNumber": 100,
                        "commonAncestorHash": _h32(0xB100),
                        "reverted": [b101_b],
                        "committed": [],
                    },
                )

            sock3 = self._sock_path("p2_c.sock")
            with MockUnixStreamServer(
                sock3, [s_probe_detect, s_probe_transient, s_probe_succeed]
            ) as srv:
                cfg3 = idx.IndexerConfig(
                    socket_path=sock3,
                    db_path=db_path,
                    backend="sqlite",
                    reconnect_base_ms=10,
                    reconnect_max_ms=20,
                    max_reconnects=4,
                    max_events=2,
                    quiet=True,
                )
                idx.EthrexStreamIndexer(cfg3, store).run()
                self.assertEqual(srv.errors, [])
                self.assertEqual(store.get_head(), (100, _h32(0xB100)))

            # P1-01: Multi-reorg replay chain `Commit(100A) -> Reorg(100A->100B) -> Reorg(100B->100C)`
            # when DB holds intermediate branch `100B` MUST reconcile cleanly to `100C`!
            b100_c = make_block(100, _h32(0xC100), _h32(99))
            c_cnt, r_cnt, ins_cnt, rev_cnt = store.apply_replay_batch(
                [
                    {"type": "chain_committed", "seq": 1, "blocks": [b100_a]},
                    {
                        "type": "chain_reorged",
                        "seq": 2,
                        "commonAncestorNumber": 99,
                        "commonAncestorHash": _h32(99),
                        "reverted": [b100_a],
                        "committed": [b100_b],
                    },
                    {
                        "type": "chain_reorged",
                        "seq": 3,
                        "commonAncestorNumber": 99,
                        "commonAncestorHash": _h32(99),
                        "reverted": [b100_b],
                        "committed": [b100_c],
                    },
                ],
                expected_replay_head=100,
            )
            self.assertEqual((c_cnt, r_cnt, ins_cnt, rev_cnt), (1, 2, 1, 1))
            self.assertEqual(store.get_head(), (100, _h32(0xC100)))

            # P2-03: Replay tip != acknowledged headBlockNumber MUST fail closed!
            b101_c = make_block(101, _h32(0xC101), _h32(0xC100))
            with self.assertRaises(idx.StreamProtocolError):
                store.apply_replay_batch(
                    [{"type": "chain_committed", "seq": 1, "blocks": [b100_c, b101_c]}],
                    expected_replay_head=100,
                )
            self.assertEqual(store.get_head(), (100, _h32(0xC100)))

            # P2-01: Batch replay with contradictory known ancestor hash MUST fail closed even if
            # the final committed block matches our stored head!
            bad_anc_b100_a = make_block(100, _h32(0xA100), _h32(0xBAD99))
            bad_anc_b100_c = make_block(100, _h32(0xC100), _h32(0xBAD99))
            with self.assertRaises(idx.StreamProtocolError):
                store.apply_replay_batch(
                    [
                        {
                            "type": "chain_reorged",
                            "seq": 1,
                            "commonAncestorNumber": 99,
                            "commonAncestorHash": _h32(0xBAD99),  # contradicts stored block #99!
                            "reverted": [bad_anc_b100_a],
                            "committed": [bad_anc_b100_c],
                        }
                    ],
                    expected_replay_head=100,
                )

            # P1-02: Second concurrent AnalyticsStore writer on the SAME on-disk DB, a HARD-LINK
            # alias to the same DB inode, OR a `file:` URI MUST all fail closed!
            with self.assertRaises(idx.ChainMismatchError):
                idx.AnalyticsStore(db_path, backend="sqlite")
            hardlink_db = str(self.tmpdir / "hardlink_alias.sqlite")
            os.link(db_path, hardlink_db)
            with self.assertRaises(idx.ChainMismatchError):
                idx.AnalyticsStore(hardlink_db, backend="sqlite")
            with self.assertRaises(ValueError):
                idx.AnalyticsStore(f"file:{db_path}", backend="sqlite")

            # P1-03: Contradictory repeated ancestors at height 99 across two reorgs (same tip hash
            # `b100_a` reverted with contradictory ancestor `0xBAD99`) MUST hit the contradictory
            # ancestor guard BEFORE mutating SQL!
            b100_a_bad_parent = make_block(100, _h32(0xA100), _h32(0xBAD99))
            b100_e = make_block(100, _h32(0xE100), _h32(0xBAD99))
            with self.assertRaisesRegex(idx.StreamProtocolError, "contradictory ancestor"):
                store.apply_replay_batch(
                    [
                        {
                            "type": "chain_reorged",
                            "seq": 1,
                            "commonAncestorNumber": 99,
                            "commonAncestorHash": _h32(99),
                            "reverted": [b100_c],
                            "committed": [b100_a],
                        },
                        {
                            "type": "chain_reorged",
                            "seq": 2,
                            "commonAncestorNumber": 99,
                            "commonAncestorHash": _h32(0xBAD99),  # contradicts height 99!
                            "reverted": [b100_a_bad_parent],
                            "committed": [b100_e],
                        },
                    ],
                    expected_replay_head=100,
                )
            self.assertEqual(store.get_head(), (100, _h32(0xC100)))

            # P1-01 step-by-step unreplaced-height check: stored `99 -> 100A -> 101A -> 102A`;
            # replay does `Commit(102A) -> Reorg(101A: 102A->102B) -> Reorg(100X: [102B,101A]->101X)
            # -> Reorg(99: [101X,100X]->100C..102C)`. Because height 100 was NEVER replaced before
            # `100X`, MUST fail closed without deleting stored `100A..102A`!
            unrep_db = str(self.tmpdir / "unreplaced_anc.sqlite")
            unrep_store = idx.AnalyticsStore(unrep_db, backend="sqlite")
            try:
                u99 = make_block(99, _h32(99), _h32(98))
                u100_a = make_block(100, _h32(0xA100), _h32(99))
                u101_a = make_block(101, _h32(0xA101), _h32(0xA100))
                u102_a = make_block(102, _h32(0xA102), _h32(0xA101))
                u102_b = make_block(102, _h32(0xB102), _h32(0xA101))
                u101_a_bad_parent = make_block(101, _h32(0xA101), _h32(0xBAD100))
                u101_x = make_block(101, _h32(0xF101), _h32(0xBAD100))
                u100_x = make_block(100, _h32(0xBAD100), _h32(99))
                u100_c = make_block(100, _h32(0xC100), _h32(99))
                u101_c = make_block(101, _h32(0xC101), _h32(0xC100))
                u102_c = make_block(102, _h32(0xC102), _h32(0xC101))
                unrep_store.ensure_chain_id(1)
                unrep_store.apply_chain_committed(1, [u99, u100_a, u101_a, u102_a])
                with self.assertRaisesRegex(
                    idx.StreamProtocolError, "unreplaced height #100"
                ):
                    unrep_store.apply_replay_batch(
                        [
                            {"type": "chain_committed", "seq": 1, "blocks": [u102_a]},
                            {
                                "type": "chain_reorged",
                                "seq": 2,
                                "commonAncestorNumber": 101,
                                "commonAncestorHash": _h32(0xA101),
                                "reverted": [u102_a],
                                "committed": [u102_b],
                            },
                            {
                                "type": "chain_reorged",
                                "seq": 3,
                                "commonAncestorNumber": 100,
                                "commonAncestorHash": _h32(0xBAD100),
                                "reverted": [u102_b, u101_a_bad_parent],
                                "committed": [u101_x],
                            },
                            {
                                "type": "chain_reorged",
                                "seq": 4,
                                "commonAncestorNumber": 99,
                                "commonAncestorHash": _h32(99),
                                "reverted": [u101_x, u100_x],
                                "committed": [u100_c, u101_c, u102_c],
                            },
                        ],
                        expected_replay_head=102,
                    )
                self.assertEqual(unrep_store.get_head(), (102, _h32(0xA102)))
                self.assertEqual(unrep_store.get_block_hash(100), _h32(0xA100))
            finally:
                unrep_store.close()

            # P1-01: Nested multi-reorg intermediate state (DB holds 99 -> 100B -> 101B; replay has
            # 100A->101A -> reorg to 100B->101B -> reorg to 100C->101C -> nested reorg 100C->101D!)
            # MUST reconcile cleanly to 100C -> 101D!
            nested_db = str(self.tmpdir / "nested_reorg.sqlite")
            nested_store = idx.AnalyticsStore(nested_db, backend="sqlite")
            try:
                nb99 = make_block(99, _h32(99), _h32(98))
                nb100_a = make_block(100, _h32(0xA100), _h32(99))
                nb101_a = make_block(101, _h32(0xA101), _h32(0xA100))
                nb100_b = make_block(100, _h32(0xB100), _h32(99))
                nb101_b = make_block(101, _h32(0xB101), _h32(0xB100))
                nb100_c = make_block(100, _h32(0xC100), _h32(99))
                nb101_c = make_block(101, _h32(0xC101), _h32(0xC100))
                nb101_d = make_block(101, _h32(0xD101), _h32(0xC100))
                nested_store.ensure_chain_id(1)
                nested_store.apply_chain_committed(1, [nb99, nb100_b, nb101_b])
                nested_store.apply_replay_batch(
                    [
                        {"type": "chain_committed", "seq": 1, "blocks": [nb100_a, nb101_a]},
                        {
                            "type": "chain_reorged",
                            "seq": 2,
                            "commonAncestorNumber": 99,
                            "commonAncestorHash": _h32(99),
                            "reverted": [nb101_a, nb100_a],
                            "committed": [nb100_b, nb101_b],
                        },
                        {
                            "type": "chain_reorged",
                            "seq": 3,
                            "commonAncestorNumber": 99,
                            "commonAncestorHash": _h32(99),
                            "reverted": [nb101_b, nb100_b],
                            "committed": [nb100_c, nb101_c],
                        },
                        {
                            "type": "chain_reorged",
                            "seq": 4,
                            "commonAncestorNumber": 100,
                            "commonAncestorHash": _h32(0xC100),
                            "reverted": [nb101_c],
                            "committed": [nb101_d],
                        },
                    ],
                    expected_replay_head=101,
                )
                self.assertEqual(nested_store.get_head(), (101, _h32(0xD101)))
                self.assertEqual(nested_store.get_block_hash(100), _h32(0xC100))
                self.assertEqual(nested_store.get_block_hash(99), _h32(99))
            finally:
                nested_store.close()

            # P2-02: fromBlock <= headBlockNumber with replayedEvents=0 MUST fail closed!
            with self.assertRaises(idx.StreamProtocolError):
                idx._validate_subscribed_ack(
                    {
                        "type": "subscribed",
                        "version": 1,
                        "chainId": 1,
                        "subscriberId": 1,
                        "headBlockNumber": 100,
                        "bufferBlocks": 256,
                        "replayedEvents": 0,
                    },
                    requested_from_block=100,
                )

            # P2-E: Non-contiguous global logIndex (999) and invalid subscribed ack bounds fail closed!
            bad_log_idx_blk = make_block(
                105,
                _h32(105),
                _h32(104),
                tx_specs=[{"hash": _h32(0x55), "gas_used": 21_000, "log_count": 1}],
                logs=[
                    {
                        "txIndex": 0,
                        "txHash": _h32(0x55),
                        "logIndex": 999,  # non-contiguous!
                        "address": _addr(1),
                        "topics": [],
                        "data": "0x",
                    }
                ],
            )
            with self.assertRaises(idx.StreamProtocolError):
                idx.parse_stream_block(bad_log_idx_blk, expect_logs=True)
            with self.assertRaises(idx.StreamProtocolError):
                idx._validate_subscribed_ack(
                    {
                        "type": "subscribed",
                        "version": 1,
                        "chainId": 1,
                        "subscriberId": 1,
                        "headBlockNumber": 10,
                        "bufferBlocks": 0,
                        "replayedEvents": 0,
                    },
                    requested_from_block=None,
                )
        finally:
            store.close()

        # P2-B & P2-03: Empty DB expecting initial block 6 (or live head 5) MUST reject both
        # future-ancestor reorgs AND live reorgs whose reverted branch stops before live head 5!
        empty_db = str(self.tmpdir / "p2_b_empty.sqlite")
        empty_store = idx.AnalyticsStore(empty_db, backend="sqlite")
        try:
            b9_a = make_block(9, _h32(0xA9), _h32(8))
            b9_b = make_block(9, _h32(0xB9), _h32(8))
            with self.assertRaises(idx.StreamProtocolError):
                empty_store.apply_chain_reorged(
                    1, 8, _h32(8), [b9_a], [b9_b], expected_initial_block=6
                )
            b4_a = make_block(4, _h32(0xA4), _h32(3))
            b4_b = make_block(4, _h32(0xB4), _h32(3))
            b5_b = make_block(5, _h32(0xB5), _h32(0xB4))
            b6_b = make_block(6, _h32(0xB6), _h32(0xB5))
            with self.assertRaises(idx.StreamProtocolError):
                empty_store.apply_chain_reorged(
                    2,
                    3,
                    _h32(3),
                    [b4_a],  # reverted tip 4 < acknowledged live head 5!
                    [b4_b, b5_b, b6_b],
                    expected_initial_block=6,
                    expected_live_head=5,
                )
            self.assertIsNone(empty_store.get_head())
        finally:
            empty_store.close()

    def test_p1_offline_same_height_and_shortening_reorg_reconciliation(self) -> None:
        """P1-01: Hash-aware overlap resume reconciles offline same-height AND shortening reorgs."""
        b99 = make_block(99, _h32(99), _h32(98))
        b100_a = make_block(100, _h32(0xA100), _h32(99))
        b100_b = make_block(100, _h32(0xB100), _h32(99))
        b101_b = make_block(101, _h32(0xB101), _h32(0xB100))

        db_path = str(self.tmpdir / "p1_01.sqlite")
        store = idx.AnalyticsStore(db_path, backend="sqlite")
        try:
            store.ensure_chain_id(1)
            store.apply_chain_committed(1, [b99, b100_a])

            # Case 1: Offline same-height replacement 100A -> 100B, followed by 101B!
            def s_same_height(conn: socket.socket, req: dict[str, Any]) -> None:
                self.assertEqual(req["fromBlock"], 100)
                _send_json(
                    conn,
                    {
                        "type": "subscribed",
                        "version": 1,
                        "chainId": 1,
                        "subscriberId": 1,
                        "headBlockNumber": 100,
                        "bufferBlocks": 256,
                        "replayedEvents": 1,
                    },
                )
                _send_json(
                    conn,
                    {
                        "type": "chain_reorged",
                        "seq": 1,
                        "commonAncestorNumber": 99,
                        "commonAncestorHash": _h32(99),
                        "reverted": [b100_a],
                        "committed": [b100_b],
                    },
                )
                _send_json(conn, {"type": "chain_committed", "seq": 2, "blocks": [b101_b]})

            sock1 = self._sock_path("same_h.sock")
            with MockUnixStreamServer(sock1, [s_same_height]) as srv:
                cfg = idx.IndexerConfig(
                    socket_path=sock1,
                    db_path=db_path,
                    backend="sqlite",
                    max_events=2,
                    max_reconnects=1,
                    quiet=True,
                )
                idx.EthrexStreamIndexer(cfg, store).run()
                self.assertEqual(srv.errors, [])
                self.assertEqual(store.get_head(), (101, _h32(0xB101)))

            # Case 2: Offline 1-block shortening reorg (stored head 101B, server shortened to 100B ->
            # fromBlock=101 == server_head + 1 returns replayedEvents=0 -> indexer probes 100!).
            def s_short_first(conn: socket.socket, req: dict[str, Any]) -> None:
                self.assertEqual(req["fromBlock"], 101)
                _send_json(
                    conn,
                    {
                        "type": "subscribed",
                        "version": 1,
                        "chainId": 1,
                        "subscriberId": 2,
                        "headBlockNumber": 100,
                        "bufferBlocks": 256,
                        "replayedEvents": 0,
                    },
                )

            def s_short_probe(conn: socket.socket, req: dict[str, Any]) -> None:
                self.assertEqual(req["fromBlock"], 100)
                _send_json(
                    conn,
                    {
                        "type": "subscribed",
                        "version": 1,
                        "chainId": 1,
                        "subscriberId": 3,
                        "headBlockNumber": 100,
                        "bufferBlocks": 256,
                        "replayedEvents": 1,
                    },
                )
                _send_json(
                    conn,
                    {
                        "type": "chain_reorged",
                        "seq": 1,
                        "commonAncestorNumber": 100,
                        "commonAncestorHash": _h32(0xB100),
                        "reverted": [b101_b],
                        "committed": [],
                    },
                )

            sock2 = self._sock_path("short_h.sock")
            with MockUnixStreamServer(sock2, [s_short_first, s_short_probe]) as srv:
                cfg2 = idx.IndexerConfig(
                    socket_path=sock2,
                    db_path=db_path,
                    backend="sqlite",
                    max_events=1,
                    max_reconnects=2,
                    quiet=True,
                )
                idx.EthrexStreamIndexer(cfg2, store).run()
                self.assertEqual(srv.errors, [])
                self.assertEqual(store.get_head(), (100, _h32(0xB100)))
                # Both reorgs preserved in reorg_history even though both had seq=1!
                self.assertEqual(
                    store.execute_query("SELECT COUNT(*) FROM reorg_history")[0][0], 2
                )
        finally:
            store.close()

    def test_p1_02_unanchored_reorg_future_ancestor_and_shortening_across_gap(self) -> None:
        """P1-02 & P2-01: Reject unanchored deletions & future-ancestor gaps; preserve cursor on gap shorten."""
        b1 = make_block(1, _h32(1), _h32(0))
        b2 = make_block(2, _h32(2), _h32(1))
        b3 = make_block(3, _h32(3), _h32(2))
        b9_a = make_block(9, _h32(0xA9), _h32(8))
        b9_b = make_block(9, _h32(0xB9), _h32(8))
        b10 = make_block(10, _h32(10), _h32(9))

        db_path = str(self.tmpdir / "p1_02.sqlite")
        store = idx.AnalyticsStore(db_path, backend="sqlite")
        try:
            store.ensure_chain_id(1)
            store.apply_chain_committed(1, [b1, b2, b3])

            # 1. Reverted tip (2) < stored head (3) MUST fail closed without deleting block 3!
            with self.assertRaises(idx.StreamProtocolError):
                store.apply_chain_reorged(2, 1, _h32(1), [b2], [])
            self.assertEqual(store.get_head(), (3, _h32(3)))
            self.assertEqual(store.get_block_hash(3), _h32(3))

            # 2. Future common ancestor (8 > stored head 3) without allow_gap MUST fail closed!
            with self.assertRaises(idx.StreamProtocolError):
                store.apply_chain_reorged(3, 8, _h32(8), [b9_a], [b9_b])
            self.assertEqual(store.get_head(), (3, _h32(3)))

            # 3. P2-01: Shortening across an audited gap (blocks [1,2,3,10] -> shorten to ancestor 9)
            #    MUST keep get_head() == (9, _h32(9)) rather than regressing to block 3!
            store.apply_chain_committed(4, [b10], allow_gap=True)
            store.apply_chain_reorged(5, 9, _h32(9), [b10], [])
            self.assertEqual(store.get_head(), (9, _h32(9)))
            # Replaying the exact same shortening reorg is idempotent (no double total_reorgs!).
            rev_cnt, _ = store.apply_chain_reorged(6, 9, _h32(9), [b10], [])
            self.assertEqual(rev_cnt, 0)
            self.assertEqual(store.execute_query("SELECT COUNT(*) FROM reorg_history")[0][0], 1)
        finally:
            store.close()

    def test_p1_03_empty_db_disconnect_before_first_event_and_transient_errors(self) -> None:
        """P1-03 & P2-05: Empty DB persists initial cursor on disconnect and retries transient errors."""
        b6 = make_block(6, _h32(6), _h32(5))
        b7 = make_block(7, _h32(7), _h32(6))

        def s_ack_then_drop(conn: socket.socket, req: dict[str, Any]) -> None:
            self.assertNotIn("fromBlock", req)
            _send_json(
                conn,
                {
                    "type": "subscribed",
                    "version": 1,
                    "chainId": 1,
                    "subscriberId": 1,
                    "headBlockNumber": 5,
                    "bufferBlocks": 256,
                    "replayedEvents": 0,
                },
            )
            # Close immediately BEFORE sending any block!

        def s_transient(conn: socket.socket, req: dict[str, Any]) -> None:
            # MUST request persisted boundary fromBlock=6!
            self.assertEqual(req["fromBlock"], 6)
            _send_json(
                conn,
                {
                    "type": "error",
                    "code": "stream_catching_up",
                    "message": "dispatcher catching up",
                },
            )

        def s_replay_6_7(conn: socket.socket, req: dict[str, Any]) -> None:
            self.assertEqual(req["fromBlock"], 6)
            _send_json(
                conn,
                {
                    "type": "subscribed",
                    "version": 1,
                    "chainId": 1,
                    "subscriberId": 2,
                    "headBlockNumber": 7,
                    "bufferBlocks": 256,
                    "replayedEvents": 1,
                },
            )
            _send_json(conn, {"type": "chain_committed", "seq": 1, "blocks": [b6, b7]})

        sock = self._sock_path("p1_03.sock")
        db_path = str(self.tmpdir / "p1_03.sqlite")
        with MockUnixStreamServer(sock, [s_ack_then_drop, s_transient, s_replay_6_7]) as srv:
            store = idx.AnalyticsStore(db_path, backend="sqlite")
            try:
                cfg = idx.IndexerConfig(
                    socket_path=sock,
                    db_path=db_path,
                    backend="sqlite",
                    reconnect_base_ms=10,
                    reconnect_max_ms=20,
                    max_reconnects=5,
                    max_events=1,
                    quiet=True,
                )
                stats = idx.EthrexStreamIndexer(cfg, store).run()
                self.assertEqual(srv.errors, [])
                self.assertEqual(stats.reconnects, 2)
                self.assertEqual(store.get_head(), (7, _h32(7)))
                self.assertIsNone(store.get_pending_from_block())
            finally:
                store.close()

    def test_p2_and_p3_strict_validation_newlines_logcount_and_frame_boundary(self) -> None:
        """P2-04, P3-01, P3-02: Trailing newline hex rejection, logCount check, and exact frame boundary."""
        # P3-01: trailing newline in address MUST fail fullmatch!
        with self.assertRaises(idx.StreamProtocolError):
            idx._require_hex20(_addr(1) + "\n", "test.addr")
        with self.assertRaises(idx.StreamProtocolError):
            idx._require_hex32(_h32(1) + "\n", "test.hash")

        # P2-04: receipt.logCount mismatch against actual logs MUST fail closed!
        bad_logcount_blk = make_block(
            1,
            _h32(1),
            _h32(0),
            tx_specs=[{"hash": _h32(0x11), "gas_used": 21_000, "log_count": 2}],
            logs=[],  # says 2 logs, sent 0!
        )
        with self.assertRaises(idx.StreamProtocolError):
            idx.parse_stream_block(
                bad_logcount_blk, expect_receipts=True, expect_logs=True, expect_state_diffs=True
            )

        # P3-02: Exact max_frame_bytes unterminated EOF is ReconnectableStreamError (not FrameTooLargeError)
        # while max_frame_bytes + 1 without newline is FrameTooLargeError!
        s1, s2 = socket.socketpair()
        try:
            s2.sendall(b"a" * 64)
            s2.shutdown(socket.SHUT_WR)
            reader = idx.BoundedNdjsonReader(s1, max_frame_bytes=64)
            with self.assertRaises(idx.ReconnectableStreamError):
                reader.read_frame()
        finally:
            s1.close()
            s2.close()

        s3, s4 = socket.socketpair()
        try:
            s4.sendall(b"a" * 65)
            reader2 = idx.BoundedNdjsonReader(s3, max_frame_bytes=64)
            with self.assertRaises(idx.FrameTooLargeError):
                reader2.read_frame()
        finally:
            s3.close()
            s4.close()

    def test_cli_main_entrypoint_and_clean_stop_event(self) -> None:
        b7 = make_block(7, _h32(7), _h32(6))

        def s_cli(conn: socket.socket, _req: dict[str, Any]) -> None:
            _send_json(
                conn,
                {
                    "type": "subscribed",
                    "version": 1,
                    "chainId": 1,
                    "subscriberId": 1,
                    "headBlockNumber": 6,
                    "bufferBlocks": 256,
                    "replayedEvents": 0,
                },
            )
            _send_json(conn, {"type": "chain_committed", "seq": 1, "blocks": [b7]})

        sock_path = self._sock_path("cli.sock")
        db_path = str(self.tmpdir / "cli.sqlite")
        with MockUnixStreamServer(sock_path, [s_cli]) as srv:
            rc = idx.main(
                [
                    "--socket",
                    sock_path,
                    "--db",
                    db_path,
                    "--sqlite",
                    "--max-events",
                    "1",
                    "--quiet",
                ]
            )
            self.assertEqual(rc, 0)
            self.assertEqual(srv.errors, [])

        store = idx.AnalyticsStore(db_path, backend="sqlite")
        try:
            self.assertEqual(store.get_head(), (7, _h32(7)))
            self.assertEqual(store.get_chain_id(), 1)
        finally:
            store.close()

        # Verify clean stop_event interruption while waiting on an idle stream.
        idle_ready = threading.Event()
        release_idle = threading.Event()

        def s_idle(conn: socket.socket, _req: dict[str, Any]) -> None:
            _send_json(
                conn,
                {
                    "type": "subscribed",
                    "version": 1,
                    "chainId": 1,
                    "subscriberId": 2,
                    "headBlockNumber": 7,
                    "bufferBlocks": 256,
                    "replayedEvents": 1,
                },
            )
            _send_json(conn, {"type": "chain_committed", "seq": 1, "blocks": [b7]})
            idle_ready.set()
            release_idle.wait(timeout=5.0)

        sock_idle = self._sock_path("idle.sock")
        with MockUnixStreamServer(sock_idle, [s_idle]):
            stop_ev = threading.Event()
            worker_exc: list[BaseException] = []

            def _run_worker() -> None:
                store2 = idx.AnalyticsStore(db_path, backend="sqlite")
                try:
                    cfg = idx.IndexerConfig(
                        socket_path=sock_idle,
                        db_path=db_path,
                        backend="sqlite",
                        socket_timeout_secs=0.05,
                        quiet=True,
                    )
                    idx.EthrexStreamIndexer(cfg, store2, stop_event=stop_ev).run()
                except BaseException as exc:  # noqa: BLE001
                    worker_exc.append(exc)
                finally:
                    store2.close()

            try:
                t = threading.Thread(target=_run_worker, daemon=True)
                t.start()
                self.assertTrue(idle_ready.wait(timeout=2.0))
                stop_ev.set()
                t.join(timeout=2.0)
                self.assertFalse(t.is_alive(), "indexer must exit promptly on stop_event")
                self.assertEqual(worker_exc, [])
            finally:
                release_idle.set()

    def test_real_duckdb_backend_if_installed(self) -> None:
        try:
            import duckdb  # type: ignore[import-not-found]
        except ImportError:
            self.skipTest("optional duckdb package not installed")

        db_path = str(self.tmpdir / "real.duckdb")
        parquet_dir = self.tmpdir / "real_parquet"
        store = idx.AnalyticsStore(
            db_path, backend="duckdb", parquet_dir=str(parquet_dir)
        )
        try:
            store.ensure_chain_id(1)
            b1 = make_block(1, _h32(1), _h32(0))
            b2 = make_block(2, _h32(2), _h32(1))
            b2_new = make_block(2, _h32(0x22), _h32(1))
            store.apply_chain_committed(1, [b1, b2])
            store.apply_chain_reorged(2, 1, _h32(1), [b2], [b2_new])

            rows = store.execute_query(
                "SELECT block_number, block_hash FROM blocks ORDER BY block_number"
            )
            self.assertEqual(rows, [(1, _h32(1)), (2, _h32(0x22))])

            pq_blocks = duckdb.sql(
                f"SELECT block_number, block_hash FROM read_parquet('{parquet_dir}/blocks/*.parquet') "
                "ORDER BY block_number"
            ).fetchall()
            self.assertEqual(pq_blocks, [(1, _h32(1)), (2, _h32(0x22))])
        finally:
            store.close()


if __name__ == "__main__":
    unittest.main()

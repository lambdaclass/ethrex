#!/usr/bin/env python3
"""Local Dune Analytics in 1 Command: Ethrex Streams (NDJSON v1) -> DuckDB / SQLite / Parquet.

Connects to an ``ethrex --stream.enabled`` Unix domain socket, validates protocol v1
continuity and chain identity, decodes canonical blocks, transactions, receipts, logs,
ERC-20 ``Transfer`` events, and exact post-execution account/storage state diffs into
DuckDB (default when installed) or SQLite (stdlib fallback), with atomic single-transaction
reorg rollbacks, hash-aware overlap resume, and a durable SQL-to-Parquet outbox for
reorg-safe per-block Parquet export.

Usage:
    python3 examples/streams/duckdb/indexer.py \\
        --socket /var/lib/ethrex/mainnet/ethrex-stream.sock \\
        --db ./mainnet.duckdb

    python3 examples/streams/duckdb/indexer.py \\
        --socket /tmp/ethrex-stream.sock \\
        --db ./mainnet.duckdb \\
        --parquet-dir ./parquet
"""

from __future__ import annotations

import argparse
import json
import os
import re
import signal
import socket
import sqlite3
import sys
import tempfile
import threading
import time
import uuid
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Sequence

try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]

# Protocol v1 limits matching crates/networking/rpc/streams.rs
STREAM_PROTOCOL_VERSION = 1
MAX_FRAME_BYTES = 64 * 1024 * 1024  # 64 MiB (MAX_WIRE_MESSAGE_BYTES)
RECV_CHUNK_BYTES = 64 * 1024  # 64 KiB
DEFAULT_SOCKET_TIMEOUT_SECS = 1.0
DEFAULT_HANDSHAKE_TIMEOUT_SECS = 10.0
MAX_SQL_INT64 = (1 << 63) - 1
MAX_U64 = (1 << 64) - 1

# Transient server handshake error codes emitted by crates/networking/rpc/streams.rs
TRANSIENT_STREAM_ERROR_CODES = frozenset(
    {
        "stream_catching_up",
        "max_subscribers_reached",
        "canonical_state_indeterminate",
        "canonical_state_unavailable",
    }
)

# keccak256("Transfer(address,address,uint256)")
ERC20_TRANSFER_TOPIC0 = (
    "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"
)

_HEX_32_RE = re.compile(r"0x[0-9a-fA-F]{64}")
_HEX_20_RE = re.compile(r"0x[0-9a-fA-F]{40}")
_HEX_ANY_RE = re.compile(r"0x[0-9a-fA-F]*")
_HEX_QTY_RE = re.compile(r"0x[0-9a-fA-F]+")
_PARQUET_BLOCK_RE = re.compile(r"^block_(\d+)\.parquet$")

EXPORT_TABLES: tuple[str, ...] = (
    "blocks",
    "transactions",
    "logs",
    "erc20_transfers",
    "state_diffs",
    "storage_diffs",
)

SCHEMA_DDL: tuple[str, ...] = (
    """
    CREATE TABLE IF NOT EXISTS indexer_meta (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    )
    """,
    """
    CREATE TABLE IF NOT EXISTS blocks (
        block_number BIGINT PRIMARY KEY,
        block_hash TEXT NOT NULL UNIQUE,
        parent_hash TEXT NOT NULL,
        state_root TEXT NOT NULL,
        receipts_root TEXT NOT NULL,
        timestamp BIGINT NOT NULL,
        gas_limit BIGINT NOT NULL,
        gas_used BIGINT NOT NULL,
        base_fee_per_gas BIGINT,
        coinbase TEXT NOT NULL,
        transaction_count INTEGER NOT NULL,
        state_diffs_available BOOLEAN NOT NULL
    )
    """,
    """
    CREATE TABLE IF NOT EXISTS transactions (
        block_number BIGINT NOT NULL,
        block_hash TEXT NOT NULL,
        tx_index INTEGER NOT NULL,
        tx_hash TEXT NOT NULL,
        succeeded BOOLEAN,
        cumulative_gas_used BIGINT,
        gas_used BIGINT,
        log_count INTEGER,
        PRIMARY KEY (block_number, tx_index)
    )
    """,
    """
    CREATE TABLE IF NOT EXISTS logs (
        block_number BIGINT NOT NULL,
        block_hash TEXT NOT NULL,
        tx_index INTEGER NOT NULL,
        tx_hash TEXT NOT NULL,
        log_index INTEGER NOT NULL,
        address TEXT NOT NULL,
        topic0 TEXT,
        topic1 TEXT,
        topic2 TEXT,
        topic3 TEXT,
        topics_json TEXT NOT NULL,
        data TEXT NOT NULL,
        PRIMARY KEY (block_number, log_index)
    )
    """,
    """
    CREATE TABLE IF NOT EXISTS erc20_transfers (
        block_number BIGINT NOT NULL,
        block_hash TEXT NOT NULL,
        tx_index INTEGER NOT NULL,
        tx_hash TEXT NOT NULL,
        log_index INTEGER NOT NULL,
        token_address TEXT NOT NULL,
        from_address TEXT NOT NULL,
        to_address TEXT NOT NULL,
        amount_hex TEXT NOT NULL,
        amount_dec TEXT NOT NULL,
        amount_approx DOUBLE NOT NULL,
        PRIMARY KEY (block_number, log_index)
    )
    """,
    """
    CREATE TABLE IF NOT EXISTS state_diffs (
        block_number BIGINT NOT NULL,
        block_hash TEXT NOT NULL,
        diff_index INTEGER NOT NULL,
        address TEXT NOT NULL,
        removed BOOLEAN NOT NULL,
        removed_storage BOOLEAN NOT NULL,
        nonce BIGINT,
        balance_hex TEXT,
        balance_dec TEXT,
        balance_eth DOUBLE,
        code_hash TEXT,
        code_bytes_len INTEGER,
        code_hex TEXT,
        storage_writes_count INTEGER NOT NULL,
        PRIMARY KEY (block_number, diff_index)
    )
    """,
    """
    CREATE TABLE IF NOT EXISTS storage_diffs (
        block_number BIGINT NOT NULL,
        block_hash TEXT NOT NULL,
        address TEXT NOT NULL,
        slot TEXT NOT NULL,
        value_hex TEXT NOT NULL,
        value_dec TEXT NOT NULL,
        PRIMARY KEY (block_number, address, slot)
    )
    """,
    """
    CREATE TABLE IF NOT EXISTS reorg_history (
        id INTEGER PRIMARY KEY,
        seq BIGINT NOT NULL,
        common_ancestor_number BIGINT NOT NULL,
        common_ancestor_hash TEXT NOT NULL,
        reverted_count INTEGER NOT NULL,
        committed_count INTEGER NOT NULL,
        reverted_hashes_json TEXT NOT NULL,
        committed_hashes_json TEXT NOT NULL,
        recorded_at_unix DOUBLE NOT NULL
    )
    """,
    """
    CREATE TABLE IF NOT EXISTS stream_gaps (
        id INTEGER PRIMARY KEY,
        previous_head_number BIGINT,
        earliest_buffered_block BIGINT,
        server_head_number BIGINT,
        reason TEXT NOT NULL,
        recorded_at_unix DOUBLE NOT NULL
    )
    """,
    """
    CREATE TABLE IF NOT EXISTS parquet_outbox (
        id INTEGER PRIMARY KEY,
        parquet_dir TEXT NOT NULL,
        op TEXT NOT NULL,
        block_number BIGINT NOT NULL
    )
    """,
)


class StreamProtocolError(RuntimeError):
    """Fatal or resync-requiring wire protocol or chain-continuity error."""


class FrameTooLargeError(StreamProtocolError):
    """Single NDJSON wire frame exceeded MAX_FRAME_BYTES."""


class ChainMismatchError(StreamProtocolError):
    """Connected stream chainId (or Parquet directory owner) does not match this database."""


class OutOfRangeGapError(StreamProtocolError):
    """Requested fromBlock is outside the server's retained replay buffer."""

    def __init__(
        self,
        message: str,
        *,
        earliest_buffered_block: int | None = None,
        head_block_number: int | None = None,
    ) -> None:
        super().__init__(message)
        self.earliest_buffered_block = earliest_buffered_block
        self.head_block_number = head_block_number


class LaggedReconnectError(StreamProtocolError):
    """Server evicted this subscriber due to lag or replay continuity reset."""

    def __init__(self, reason: str, head_block_number: int | None = None) -> None:
        super().__init__(reason)
        self.reason = reason
        self.head_block_number = head_block_number


class ReconnectableStreamError(StreamProtocolError):
    """Transient transport/EOF/sequence error that should trigger clean reconnect."""


class _ShorteningReorgProbeNeeded(Exception):
    """Internal signal that server_head < stored_head on reconnect and needs lower fromBlock."""

    def __init__(self, server_head_number: int) -> None:
        super().__init__(f"server head #{server_head_number} < stored head")
        self.server_head_number = server_head_number


@dataclass(frozen=True)
class IndexerConfig:
    socket_path: str
    db_path: str
    backend: str = "auto"  # auto | duckdb | sqlite
    parquet_dir: str | None = None
    from_block: int | None = None
    include_receipts: bool = True
    include_logs: bool = True
    include_state_diffs: bool = True
    on_gap: str = "fail"  # fail | live
    reconnect_base_ms: int = 250
    reconnect_max_ms: int = 5000
    max_reconnects: int = 0  # 0 = unlimited
    max_events: int | None = None  # optional test/batch stop after N chain events
    socket_timeout_secs: float = DEFAULT_SOCKET_TIMEOUT_SECS
    handshake_timeout_secs: float = DEFAULT_HANDSHAKE_TIMEOUT_SECS
    max_frame_bytes: int = MAX_FRAME_BYTES
    quiet: bool = False


@dataclass(frozen=True)
class IndexerStats:
    committed_events: int = 0
    reorg_events: int = 0
    blocks_indexed: int = 0
    blocks_reverted: int = 0
    reconnects: int = 0
    lagged_events: int = 0


def _require_nonneg_int(val: Any, field: str, *, max_val: int = MAX_SQL_INT64) -> int:
    if isinstance(val, bool) or not isinstance(val, int) or val < 0 or val > max_val:
        raise StreamProtocolError(
            f"invalid integer field {field!r}: expected 0..={max_val}, got {val!r}"
        )
    return val


def _require_bool(val: Any, field: str) -> bool:
    if not isinstance(val, bool):
        raise StreamProtocolError(
            f"invalid boolean field {field!r}: expected bool, got {val!r}"
        )
    return val


def _require_hex32(val: Any, field: str) -> str:
    if not isinstance(val, str) or _HEX_32_RE.fullmatch(val) is None:
        raise StreamProtocolError(
            f"invalid 32-byte hex field {field!r}: got {val!r}"
        )
    return val.lower()


def _require_hex20(val: Any, field: str) -> str:
    if not isinstance(val, str) or _HEX_20_RE.fullmatch(val) is None:
        raise StreamProtocolError(
            f"invalid 20-byte hex field {field!r}: got {val!r}"
        )
    return val.lower()


def _require_hex_bytes(val: Any, field: str) -> str:
    if (
        not isinstance(val, str)
        or _HEX_ANY_RE.fullmatch(val) is None
        or len(val) % 2 != 0
    ):
        raise StreamProtocolError(
            f"invalid byte-hex field {field!r}: got {val!r}"
        )
    return val.lower()


def _require_hex_u256(val: Any, field: str) -> tuple[str, int]:
    if not isinstance(val, str) or _HEX_QTY_RE.fullmatch(val) is None:
        raise StreamProtocolError(
            f"invalid hex quantity field {field!r}: got {val!r}"
        )
    parsed = int(val, 16)
    if parsed < 0 or parsed >= (1 << 256):
        raise StreamProtocolError(
            f"u256 field {field!r} out of range: got {val!r}"
        )
    return val.lower(), parsed


def decode_erc20_transfer(
    topics: Sequence[str], data_hex: str
) -> tuple[str, str, str, str, float] | None:
    """Decode a standard ERC-20 ``Transfer(address indexed from, address indexed to, uint256 value)``.

    Strictly requires ``len(topics) == 3`` (excluding ERC-721 ``Transfer`` logs which have 4 topics),
    valid zero-padded 20-byte indexed addresses in ``topics[1]`` and ``topics[2]``, and an exact
    32-byte ABI-encoded ``uint256`` in ``data``.
    """
    if len(topics) != 3:
        return None
    if topics[0].lower() != ERC20_TRANSFER_TOPIC0:
        return None
    t1 = topics[1].lower()
    t2 = topics[2].lower()
    if _HEX_32_RE.fullmatch(t1) is None or _HEX_32_RE.fullmatch(t2) is None:
        return None
    # Upper 12 bytes (24 hex chars after '0x') MUST be zero for a valid ABI-encoded address.
    if t1[2:26] != "0" * 24 or t2[2:26] != "0" * 24:
        return None
    if _HEX_32_RE.fullmatch(data_hex) is None:
        return None
    from_addr = "0x" + t1[26:]
    to_addr = "0x" + t2[26:]
    amount_int = int(data_hex, 16)
    amount_hex = hex(amount_int)
    amount_dec = str(amount_int)
    return (from_addr, to_addr, amount_hex, amount_dec, float(amount_int))


def parse_stream_block(
    raw: Any,
    *,
    expect_receipts: bool = False,
    expect_logs: bool = False,
    expect_state_diffs: bool = False,
) -> dict[str, Any]:
    """Validate and normalize a single ``StreamBlockData`` JSON object from Ethrex Streams v1."""
    if not isinstance(raw, dict):
        raise StreamProtocolError(f"block must be an object, got {type(raw).__name__}")

    number = _require_nonneg_int(raw.get("number"), "block.number")
    block_hash = _require_hex32(raw.get("hash"), "block.hash")
    parent_hash = _require_hex32(raw.get("parentHash"), "block.parentHash")
    state_root = _require_hex32(raw.get("stateRoot"), "block.stateRoot")
    receipts_root = _require_hex32(raw.get("receiptsRoot"), "block.receiptsRoot")
    timestamp = _require_nonneg_int(raw.get("timestamp"), "block.timestamp")
    gas_limit = _require_nonneg_int(raw.get("gasLimit"), "block.gasLimit")
    gas_used = _require_nonneg_int(raw.get("gasUsed"), "block.gasUsed")
    base_fee_raw = raw.get("baseFeePerGas")
    base_fee_per_gas = (
        None
        if base_fee_raw is None
        else _require_nonneg_int(base_fee_raw, "block.baseFeePerGas")
    )
    coinbase = _require_hex20(raw.get("coinbase"), "block.coinbase")
    tx_count = _require_nonneg_int(raw.get("transactionCount"), "block.transactionCount")

    tx_hashes_raw = raw.get("transactionHashes")
    if not isinstance(tx_hashes_raw, list):
        raise StreamProtocolError("block.transactionHashes must be a list")
    tx_hashes = [
        _require_hex32(h, f"block.transactionHashes[{i}]")
        for i, h in enumerate(tx_hashes_raw)
    ]
    if len(tx_hashes) != tx_count:
        raise StreamProtocolError(
            f"block #{number} transactionCount ({tx_count}) != len(transactionHashes) ({len(tx_hashes)})"
        )

    # Receipts
    receipts_present = "receipts" in raw and raw["receipts"] is not None
    if expect_receipts and not receipts_present:
        raise StreamProtocolError(
            f"block #{number} missing required 'receipts' array when includeReceipts=true"
        )
    receipts_by_index: dict[int, dict[str, Any]] = {}
    if receipts_present:
        receipts_raw = raw["receipts"]
        if not isinstance(receipts_raw, list):
            raise StreamProtocolError("block.receipts must be a list")
        if len(receipts_raw) != tx_count:
            raise StreamProtocolError(
                f"block #{number} len(receipts) ({len(receipts_raw)}) != transactionCount ({tx_count})"
            )
        prev_cum_gas = 0
        for expected_idx, r in enumerate(receipts_raw):
            if not isinstance(r, dict):
                raise StreamProtocolError("receipt entry must be an object")
            tx_idx = _require_nonneg_int(r.get("txIndex"), "receipt.txIndex")
            if tx_idx != expected_idx:
                raise StreamProtocolError(
                    f"block #{number} receipt.txIndex mismatch: expected {expected_idx}, got {tx_idx}"
                )
            tx_hash = _require_hex32(r.get("txHash"), "receipt.txHash")
            if tx_hash != tx_hashes[tx_idx]:
                raise StreamProtocolError(
                    f"block #{number} receipt.txHash mismatch at txIndex {tx_idx}"
                )
            succeeded = _require_bool(r.get("succeeded"), "receipt.succeeded")
            cum_gas = _require_nonneg_int(
                r.get("cumulativeGasUsed"), "receipt.cumulativeGasUsed"
            )
            if cum_gas < prev_cum_gas:
                raise StreamProtocolError(
                    f"block #{number} non-monotonic cumulativeGasUsed at txIndex {tx_idx}"
                )
            tx_gas_used = cum_gas - prev_cum_gas
            prev_cum_gas = cum_gas
            log_count = _require_nonneg_int(r.get("logCount"), "receipt.logCount")
            receipts_by_index[tx_idx] = {
                "succeeded": succeeded,
                "cumulative_gas_used": cum_gas,
                "gas_used": tx_gas_used,
                "log_count": log_count,
            }

    transactions: list[tuple[Any, ...]] = []
    for idx, tx_hash in enumerate(tx_hashes):
        rec = receipts_by_index.get(idx)
        transactions.append(
            (
                number,
                block_hash,
                idx,
                tx_hash,
                None if rec is None else rec["succeeded"],
                None if rec is None else rec["cumulative_gas_used"],
                None if rec is None else rec["gas_used"],
                None if rec is None else rec["log_count"],
            )
        )

    # Logs & ERC-20 Transfers
    logs_present = "logs" in raw and raw["logs"] is not None
    if expect_logs and not logs_present:
        raise StreamProtocolError(
            f"block #{number} missing required 'logs' array when includeLogs=true"
        )
    logs_rows: list[tuple[Any, ...]] = []
    erc20_rows: list[tuple[Any, ...]] = []
    logs_per_tx: dict[int, int] = {}
    if logs_present:
        logs_raw = raw["logs"]
        if not isinstance(logs_raw, list):
            raise StreamProtocolError("block.logs must be a list")
        for expected_log_idx, lg in enumerate(logs_raw):
            if not isinstance(lg, dict):
                raise StreamProtocolError("log entry must be an object")
            tx_idx = _require_nonneg_int(lg.get("txIndex"), "log.txIndex")
            if tx_idx >= tx_count:
                raise StreamProtocolError(
                    f"block #{number} log.txIndex {tx_idx} >= transactionCount {tx_count}"
                )
            tx_hash = _require_hex32(lg.get("txHash"), "log.txHash")
            if tx_hash != tx_hashes[tx_idx]:
                raise StreamProtocolError(
                    f"block #{number} log.txHash mismatch at txIndex {tx_idx}"
                )
            log_idx = _require_nonneg_int(lg.get("logIndex"), "log.logIndex")
            if log_idx != expected_log_idx:
                raise StreamProtocolError(
                    f"block #{number} non-contiguous logIndex: expected {expected_log_idx}, got {log_idx}"
                )
            logs_per_tx[tx_idx] = logs_per_tx.get(tx_idx, 0) + 1
            addr = _require_hex20(lg.get("address"), "log.address")
            topics_raw = lg.get("topics")
            if not isinstance(topics_raw, list):
                raise StreamProtocolError("log.topics must be a list")
            topics = [
                _require_hex32(t, f"log.topics[{ti}]")
                for ti, t in enumerate(topics_raw)
            ]
            data_hex = _require_hex_bytes(lg.get("data"), "log.data")
            logs_rows.append(
                (
                    number,
                    block_hash,
                    tx_idx,
                    tx_hash,
                    log_idx,
                    addr,
                    topics[0] if len(topics) > 0 else None,
                    topics[1] if len(topics) > 1 else None,
                    topics[2] if len(topics) > 2 else None,
                    topics[3] if len(topics) > 3 else None,
                    json.dumps(topics),
                    data_hex,
                )
            )
            decoded = decode_erc20_transfer(topics, data_hex)
            if decoded is not None:
                from_addr, to_addr, amount_hex, amount_dec, amount_approx = decoded
                erc20_rows.append(
                    (
                        number,
                        block_hash,
                        tx_idx,
                        tx_hash,
                        log_idx,
                        addr,
                        from_addr,
                        to_addr,
                        amount_hex,
                        amount_dec,
                        amount_approx,
                    )
                )

        # Cross-check per-tx receipt logCount against actual logs when both are present.
        if receipts_present:
            for tx_idx, rec in receipts_by_index.items():
                actual_cnt = logs_per_tx.get(tx_idx, 0)
                if actual_cnt != rec["log_count"]:
                    raise StreamProtocolError(
                        f"block #{number} tx #{tx_idx} receipt.logCount ({rec['log_count']}) "
                        f"!= actual logs ({actual_cnt})"
                    )

    # State diffs: explicit list when available, explicit null when evicted/unavailable,
    # omitted only when includeStateDiffs=false.
    if expect_state_diffs and "stateDiffs" not in raw:
        raise StreamProtocolError(
            f"block #{number} missing required 'stateDiffs' field when includeStateDiffs=true"
        )
    state_diffs_available = False
    state_diff_rows: list[tuple[Any, ...]] = []
    storage_diff_rows: list[tuple[Any, ...]] = []
    if "stateDiffs" in raw and raw["stateDiffs"] is not None:
        diffs_raw = raw["stateDiffs"]
        if not isinstance(diffs_raw, list):
            raise StreamProtocolError("block.stateDiffs must be a list or null")
        state_diffs_available = True
        seen_storage_keys: set[tuple[str, str]] = set()
        for diff_idx, upd in enumerate(diffs_raw):
            if not isinstance(upd, dict):
                raise StreamProtocolError("stateDiff entry must be an object")
            addr = _require_hex20(upd.get("address"), "stateDiff.address")
            removed = _require_bool(upd.get("removed"), "stateDiff.removed")
            removed_storage = _require_bool(
                upd.get("removedStorage"), "stateDiff.removedStorage"
            )
            nonce = (
                None
                if upd.get("nonce") is None
                else _require_nonneg_int(upd.get("nonce"), "stateDiff.nonce")
            )
            balance_hex: str | None = None
            balance_dec: str | None = None
            balance_eth: float | None = None
            if upd.get("balance") is not None:
                balance_hex, bal_int = _require_hex_u256(
                    upd["balance"], "stateDiff.balance"
                )
                balance_dec = str(bal_int)
                balance_eth = bal_int / 1e18
            code_hash = (
                None
                if upd.get("codeHash") is None
                else _require_hex32(upd["codeHash"], "stateDiff.codeHash")
            )
            code_hex: str | None = None
            code_bytes_len: int | None = None
            if upd.get("code") is not None:
                code_hex = _require_hex_bytes(upd["code"], "stateDiff.code")
                code_bytes_len = (len(code_hex) - 2) // 2

            storage_raw = upd.get("storage")
            if not isinstance(storage_raw, dict):
                raise StreamProtocolError("stateDiff.storage must be an object")
            for slot_raw, val_raw in storage_raw.items():
                slot = _require_hex32(slot_raw, "stateDiff.storage.slot")
                val_hex, val_int = _require_hex_u256(
                    val_raw, f"stateDiff.storage[{slot}]"
                )
                if (addr, slot) in seen_storage_keys:
                    raise StreamProtocolError(
                        f"block #{number} duplicate storage diff ({addr}, {slot})"
                    )
                seen_storage_keys.add((addr, slot))
                storage_diff_rows.append(
                    (number, block_hash, addr, slot, val_hex, str(val_int))
                )

            state_diff_rows.append(
                (
                    number,
                    block_hash,
                    diff_idx,
                    addr,
                    removed,
                    removed_storage,
                    nonce,
                    balance_hex,
                    balance_dec,
                    balance_eth,
                    code_hash,
                    code_bytes_len,
                    code_hex,
                    len(storage_raw),
                )
            )

    block_row = (
        number,
        block_hash,
        parent_hash,
        state_root,
        receipts_root,
        timestamp,
        gas_limit,
        gas_used,
        base_fee_per_gas,
        coinbase,
        tx_count,
        state_diffs_available,
    )
    return {
        "number": number,
        "hash": block_hash,
        "parent_hash": parent_hash,
        "block_row": block_row,
        "transactions": transactions,
        "logs": logs_rows,
        "erc20_transfers": erc20_rows,
        "state_diffs": state_diff_rows,
        "storage_diffs": storage_diff_rows,
    }


def _validate_ascending_blocks(blocks: list[dict[str, Any]], label: str) -> None:
    for i in range(1, len(blocks)):
        prev = blocks[i - 1]
        cur = blocks[i]
        if cur["number"] != prev["number"] + 1:
            raise StreamProtocolError(
                f"{label} block numbers not contiguous ascending: #{prev['number']} -> #{cur['number']}"
            )
        if cur["parent_hash"] != prev["hash"]:
            raise StreamProtocolError(
                f"{label} parentHash discontinuity at #{cur['number']}: "
                f"parentHash={cur['parent_hash']} != prev.hash={prev['hash']}"
            )


def _validate_descending_reverted(
    reverted: list[dict[str, Any]],
    common_ancestor_number: int,
    common_ancestor_hash: str,
) -> None:
    if not reverted:
        raise StreamProtocolError("chain_reorged reverted list must be non-empty")
    for i in range(1, len(reverted)):
        newer = reverted[i - 1]
        older = reverted[i]
        if newer["number"] != older["number"] + 1:
            raise StreamProtocolError(
                f"chain_reorged reverted blocks not contiguous descending: "
                f"#{newer['number']} -> #{older['number']}"
            )
        if newer["parent_hash"] != older["hash"]:
            raise StreamProtocolError(
                f"chain_reorged reverted parentHash mismatch at #{newer['number']}"
            )
    oldest = reverted[-1]
    if oldest["number"] != common_ancestor_number + 1:
        raise StreamProtocolError(
            f"chain_reorged oldest reverted block #{oldest['number']} != "
            f"commonAncestorNumber + 1 ({common_ancestor_number + 1})"
        )
    if oldest["parent_hash"] != common_ancestor_hash:
        raise StreamProtocolError(
            f"chain_reorged oldest reverted parentHash {oldest['parent_hash']} != "
            f"commonAncestorHash {common_ancestor_hash}"
        )


def _fsync_dir(dir_path: Path) -> None:
    if os.name != "posix":
        return
    fd = os.open(str(dir_path), os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def _build_pyarrow_schemas(pa: Any) -> dict[str, Any]:
    """Fixed explicit Arrow schemas so empty / all-null blocks remain dataset-compatible."""
    return {
        "blocks": pa.schema(
            [
                ("block_number", pa.int64()),
                ("block_hash", pa.string()),
                ("parent_hash", pa.string()),
                ("state_root", pa.string()),
                ("receipts_root", pa.string()),
                ("timestamp", pa.int64()),
                ("gas_limit", pa.int64()),
                ("gas_used", pa.int64()),
                ("base_fee_per_gas", pa.int64()),
                ("coinbase", pa.string()),
                ("transaction_count", pa.int32()),
                ("state_diffs_available", pa.bool_()),
            ]
        ),
        "transactions": pa.schema(
            [
                ("block_number", pa.int64()),
                ("block_hash", pa.string()),
                ("tx_index", pa.int32()),
                ("tx_hash", pa.string()),
                ("succeeded", pa.bool_()),
                ("cumulative_gas_used", pa.int64()),
                ("gas_used", pa.int64()),
                ("log_count", pa.int32()),
            ]
        ),
        "logs": pa.schema(
            [
                ("block_number", pa.int64()),
                ("block_hash", pa.string()),
                ("tx_index", pa.int32()),
                ("tx_hash", pa.string()),
                ("log_index", pa.int32()),
                ("address", pa.string()),
                ("topic0", pa.string()),
                ("topic1", pa.string()),
                ("topic2", pa.string()),
                ("topic3", pa.string()),
                ("topics_json", pa.string()),
                ("data", pa.string()),
            ]
        ),
        "erc20_transfers": pa.schema(
            [
                ("block_number", pa.int64()),
                ("block_hash", pa.string()),
                ("tx_index", pa.int32()),
                ("tx_hash", pa.string()),
                ("log_index", pa.int32()),
                ("token_address", pa.string()),
                ("from_address", pa.string()),
                ("to_address", pa.string()),
                ("amount_hex", pa.string()),
                ("amount_dec", pa.string()),
                ("amount_approx", pa.float64()),
            ]
        ),
        "state_diffs": pa.schema(
            [
                ("block_number", pa.int64()),
                ("block_hash", pa.string()),
                ("diff_index", pa.int32()),
                ("address", pa.string()),
                ("removed", pa.bool_()),
                ("removed_storage", pa.bool_()),
                ("nonce", pa.int64()),
                ("balance_hex", pa.string()),
                ("balance_dec", pa.string()),
                ("balance_eth", pa.float64()),
                ("code_hash", pa.string()),
                ("code_bytes_len", pa.int32()),
                ("code_hex", pa.string()),
                ("storage_writes_count", pa.int32()),
            ]
        ),
        "storage_diffs": pa.schema(
            [
                ("block_number", pa.int64()),
                ("block_hash", pa.string()),
                ("address", pa.string()),
                ("slot", pa.string()),
                ("value_hex", pa.string()),
                ("value_dec", pa.string()),
            ]
        ),
    }


class ParquetExporter:
    """Reorg-safe per-block Parquet exporter supporting DuckDB native COPY or PyArrow.

    Acquires a non-blocking exclusive OS kernel lock (``fcntl.flock`` on ``.ethrex_parquet.lock``)
    for the full lifetime of the exporter and atomically pins ``.ethrex_parquet_owner.json`` to
    ``(db_instance_id, chain_id)`` via ``O_CREAT | O_EXCL`` on initial creation so concurrent
    writers or foreign databases can never corrupt or delete each other's partitions.
    """

    OWNER_META_FILE = ".ethrex_parquet_owner.json"
    LOCK_FILE = ".ethrex_parquet.lock"

    def __init__(
        self,
        root_dir: str,
        backend_name: str,
        *,
        db_instance_id: str,
        chain_id: int | None = None,
        duckdb_conn: Any = None,
    ) -> None:
        self.root = Path(root_dir).resolve()
        self.backend_name = backend_name
        self.db_instance_id = db_instance_id
        self._duckdb_conn = duckdb_conn
        self._pyarrow: Any = None
        self._pq: Any = None
        self._pa_schemas: dict[str, Any] = {}
        self._lock_fd: int | None = None

        if backend_name != "duckdb":
            try:
                import pyarrow as pa  # type: ignore[import-not-found]
                import pyarrow.parquet as pq  # type: ignore[import-not-found]

                self._pyarrow = pa
                self._pq = pq
                self._pa_schemas = _build_pyarrow_schemas(pa)
            except ImportError as exc:
                raise RuntimeError(
                    "--parquet-dir on the sqlite backend requires 'pyarrow' "
                    "(or install 'duckdb' to use native DuckDB Parquet export): "
                    "pip install duckdb  # or pip install pyarrow"
                ) from exc

        self.root.mkdir(parents=True, exist_ok=True)
        for table in EXPORT_TABLES:
            (self.root / table).mkdir(parents=True, exist_ok=True)
        self._acquire_exclusive_lock()
        try:
            self.verify_or_claim_owner(chain_id=chain_id)
        except Exception:
            self.close()
            raise

    def _acquire_exclusive_lock(self) -> None:
        lock_path = self.root / self.LOCK_FILE
        fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o600)
        if fcntl is not None:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError as exc:
                os.close(fd)
                raise ChainMismatchError(
                    f"parquet directory {self.root} is already locked by another active writer"
                ) from exc
            except Exception:
                os.close(fd)
                raise
        self._lock_fd = fd

    def close(self) -> None:
        if self._lock_fd is not None:
            fd = self._lock_fd
            self._lock_fd = None
            try:
                if fcntl is not None:
                    fcntl.flock(fd, fcntl.LOCK_UN)
            finally:
                os.close(fd)

    def _owner_meta_path(self) -> Path:
        return self.root / self.OWNER_META_FILE

    def verify_or_claim_owner(self, *, chain_id: int | None = None) -> None:
        meta_path = self._owner_meta_path()
        if meta_path.exists():
            try:
                data = json.loads(meta_path.read_text(encoding="utf-8"))
            except (OSError, json.JSONDecodeError) as exc:
                raise ChainMismatchError(
                    f"corrupt Parquet ownership marker {meta_path}: {exc}"
                ) from exc
            if data.get("db_instance_id") != self.db_instance_id:
                raise ChainMismatchError(
                    f"parquet directory {self.root} belongs to a different database "
                    f"(owner={data.get('db_instance_id')!r}, ours={self.db_instance_id!r})"
                )
            existing_chain = data.get("chain_id")
            if existing_chain is not None and chain_id is not None and existing_chain != chain_id:
                raise ChainMismatchError(
                    f"parquet directory {self.root} chain_id={existing_chain} != {chain_id}"
                )
            if existing_chain is None and chain_id is not None:
                self._write_owner_meta(chain_id=chain_id, exclusive_create=False)
            return

        # Refuse to claim a directory that already contains unmanaged Parquet partitions!
        for table in EXPORT_TABLES:
            table_dir = self.root / table
            if table_dir.is_dir() and any(
                _PARQUET_BLOCK_RE.match(p.name) for p in table_dir.iterdir()
            ):
                raise ChainMismatchError(
                    f"parquet directory {self.root} already contains unowned partitions in {table}/"
                )
        self._write_owner_meta(chain_id=chain_id, exclusive_create=True)

    def _write_owner_meta(self, *, chain_id: int | None, exclusive_create: bool) -> None:
        meta_path = self._owner_meta_path()
        payload = json.dumps(
            {"db_instance_id": self.db_instance_id, "chain_id": chain_id},
            sort_keys=True,
        ).encode("utf-8")
        if exclusive_create:
            try:
                fd = os.open(
                    str(meta_path),
                    os.O_WRONLY | os.O_CREAT | os.O_EXCL,
                    0o600,
                )
            except FileExistsError as exc:
                raise ChainMismatchError(
                    f"concurrent Parquet ownership claim detected at {meta_path}"
                ) from exc
            with os.fdopen(fd, "wb") as f:
                f.write(payload)
                f.flush()
                os.fsync(f.fileno())
            _fsync_dir(self.root)
            return

        fd, tmp_name = tempfile.mkstemp(
            prefix=".owner_", suffix=".json.tmp", dir=str(self.root)
        )
        try:
            with os.fdopen(fd, "wb") as f:
                f.write(payload)
                f.flush()
                os.fsync(f.fileno())
            os.replace(tmp_name, meta_path)
            _fsync_dir(self.root)
        except Exception:
            if os.path.exists(tmp_name):
                os.unlink(tmp_name)
            raise

    def _block_file(self, table: str, block_number: int) -> Path:
        return self.root / table / f"block_{block_number:012d}.parquet"

    def _write_duckdb_table_block(self, table: str, block_number: int) -> None:
        if table not in EXPORT_TABLES:
            raise ValueError(f"unsupported export table: {table}")
        blk = _require_nonneg_int(block_number, "parquet.block_number")
        target = self._block_file(table, blk)
        table_dir = target.parent
        stage_dir = tempfile.mkdtemp(prefix=f".block_{blk:012d}_", dir=str(table_dir))
        tmp_path = os.path.join(stage_dir, "part.parquet")
        escaped_path = tmp_path.replace("'", "''")
        try:
            self._duckdb_conn.execute(
                f"COPY (SELECT * FROM {table} WHERE block_number = {blk}) "
                f"TO '{escaped_path}' (FORMAT PARQUET)"
            )
            with open(tmp_path, "rb") as f:
                os.fsync(f.fileno())
            os.replace(tmp_path, target)
            _fsync_dir(table_dir)
        finally:
            if os.path.exists(tmp_path):
                os.unlink(tmp_path)
            if os.path.isdir(stage_dir):
                os.rmdir(stage_dir)

    def _write_pyarrow_table_block(
        self,
        table: str,
        block_number: int,
        columns: Sequence[str],
        rows: Sequence[Sequence[Any]],
    ) -> None:
        blk = _require_nonneg_int(block_number, "parquet.block_number")
        target = self._block_file(table, blk)
        table_dir = target.parent
        schema = self._pa_schemas[table]
        col_data: dict[str, list[Any]] = {c: [] for c in columns}
        for row in rows:
            for col_name, val in zip(columns, row):
                col_data[col_name].append(val)
        # Convert SQLite 0/1 ints cleanly into booleans for Arrow bool columns.
        bool_cols = {
            f.name for f in schema if self._pyarrow.types.is_boolean(f.type)
        }
        for bc in bool_cols:
            if bc in col_data:
                col_data[bc] = [None if v is None else bool(v) for v in col_data[bc]]
        pa_table = self._pyarrow.table(col_data, schema=schema)
        fd, tmp_name = tempfile.mkstemp(
            prefix=f".block_{blk:012d}.", suffix=".parquet.tmp", dir=str(table_dir)
        )
        os.close(fd)
        try:
            self._pq.write_table(pa_table, tmp_name)
            with open(tmp_name, "rb") as f:
                os.fsync(f.fileno())
            os.replace(tmp_name, target)
            _fsync_dir(table_dir)
        except Exception:
            if os.path.exists(tmp_name):
                os.unlink(tmp_name)
            raise

    def export_block(self, store: "AnalyticsStore", block_number: int) -> None:
        if self.backend_name == "duckdb" and self._duckdb_conn is not None:
            for table in EXPORT_TABLES:
                self._write_duckdb_table_block(table, block_number)
        else:
            for table in EXPORT_TABLES:
                cols, rows = store.fetch_table_rows_for_block(table, block_number)
                self._write_pyarrow_table_block(table, block_number, cols, rows)

    def rollback_above(self, common_ancestor_number: int) -> list[Path]:
        """Remove all exported Parquet partition files for blocks strictly above common_ancestor_number."""
        removed: list[Path] = []
        for table in EXPORT_TABLES:
            table_dir = self.root / table
            if not table_dir.is_dir():
                continue
            changed = False
            for entry in sorted(table_dir.iterdir()):
                m = _PARQUET_BLOCK_RE.match(entry.name)
                if m and int(m.group(1)) > common_ancestor_number:
                    entry.unlink()
                    removed.append(entry)
                    changed = True
            if changed:
                _fsync_dir(table_dir)
        return removed


class AnalyticsStore:
    """ACID transactional store backed by DuckDB (preferred) or SQLite (stdlib fallback).

    Includes a durable ``parquet_outbox`` table written atomically inside each SQL commit/reorg
    transaction and reconciled immediately after commit AND on startup so SQL and Parquet can
    never permanently diverge after an export crash.
    """

    def __init__(
        self,
        db_path: str,
        backend: str = "auto",
        parquet_dir: str | None = None,
    ) -> None:
        self.db_path = db_path
        self._db_lock_fd: int | None = None
        self.parquet: ParquetExporter | None = None
        self._bound_parquet_dir: str | None = (
            str(Path(parquet_dir).resolve()) if parquet_dir is not None else None
        )
        if db_path.startswith("file:"):
            raise ValueError(
                "SQLite 'file:' URIs are not supported (they bypass exclusive DB locking); "
                "pass a regular filesystem path or ':memory:'"
            )
        self._acquire_db_writer_lock(db_path)
        try:
            self.backend_name, self._conn = self._open_backend(db_path, backend)
        except Exception:
            self._release_db_writer_lock()
            raise
        try:
            try:
                self._init_schema()
            except sqlite3.OperationalError as exc:
                if "locked" in str(exc).lower():
                    raise ChainMismatchError(
                        f"database {db_path} is already locked by another active writer"
                    ) from exc
                raise
            self.db_instance_id = self._ensure_db_instance_id()
            if self._bound_parquet_dir is not None:
                self._bind_parquet_destination(self._bound_parquet_dir)
                self.parquet = ParquetExporter(
                    self._bound_parquet_dir,
                    self.backend_name,
                    db_instance_id=self.db_instance_id,
                    chain_id=self.get_chain_id(),
                    duckdb_conn=self._conn if self.backend_name == "duckdb" else None,
                )
                self._schedule_detached_parquet_rebuild_if_needed()
                self.reconcile_parquet()
        except Exception:
            self.close()
            raise

    def _acquire_db_writer_lock(self, db_path: str) -> None:
        if db_path == ":memory:":
            return
        resolved = Path(db_path).resolve()
        resolved.parent.mkdir(parents=True, exist_ok=True)
        lock_path = resolved.parent / f".{resolved.name}.writer.lock"
        fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o600)
        if fcntl is not None:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError as exc:
                os.close(fd)
                raise ChainMismatchError(
                    f"database {resolved} is already locked by another active indexer writer"
                ) from exc
            except Exception:
                os.close(fd)
                raise
        self._db_lock_fd = fd

    def _release_db_writer_lock(self) -> None:
        if self._db_lock_fd is not None:
            fd = self._db_lock_fd
            self._db_lock_fd = None
            try:
                if fcntl is not None:
                    fcntl.flock(fd, fcntl.LOCK_UN)
            finally:
                os.close(fd)

    def _assert_parquet_fence(self) -> None:
        """Verify inside an active SQL transaction that no foreign writer rebound parquet_dir."""
        if self._bound_parquet_dir is None:
            return
        bound = self._get_meta("parquet_dir")
        if bound != self._bound_parquet_dir:
            raise ChainMismatchError(
                f"parquet_dir fence violated: DB bound to {bound!r}, "
                f"this writer is bound to {self._bound_parquet_dir!r}"
            )

    def _bind_parquet_destination(self, resolved_dir: str) -> None:
        self._begin()
        try:
            bound = self._get_meta("parquet_dir")
            if bound is None:
                # First-ever Parquet attachment on an already-populated DB schedules full export (P2-06).
                existing_blocks = int(
                    self.execute_query("SELECT COUNT(*) FROM blocks")[0][0]
                )
                if existing_blocks > 0:
                    self._set_meta("parquet_detached", "1")
            elif bound != resolved_dir:
                pending = int(
                    self.execute_query("SELECT COUNT(*) FROM parquet_outbox")[0][0]
                )
                if pending > 0:
                    raise ChainMismatchError(
                        f"parquet_outbox has {pending} pending op(s) for {bound!r}; "
                        f"cannot switch to different --parquet-dir {resolved_dir!r}"
                    )
                # Switching to a fresh destination requires exporting existing canonical blocks.
                self._set_meta("parquet_detached", "1")
            self._set_meta("parquet_dir", resolved_dir)
            self._commit()
        except Exception:
            self._rollback()
            raise

    def _schedule_detached_parquet_rebuild_if_needed(self) -> None:
        if self.parquet is None:
            return
        self._begin()
        try:
            self._assert_parquet_fence()
            if self._get_meta("parquet_detached") == "1":
                self._conn.execute("DELETE FROM parquet_outbox")
                self._enqueue_parquet_op("rollback_above", -1)
                for (blk_num,) in self.execute_query(
                    "SELECT block_number FROM blocks ORDER BY block_number ASC"
                ):
                    self._enqueue_parquet_op("export_block", int(blk_num))
                self._delete_meta("parquet_detached")
            self._commit()
        except Exception:
            self._rollback()
            raise

    def _mark_parquet_detached_if_configured(self) -> None:
        if self.parquet is None and self._get_meta("parquet_dir") is not None:
            self._set_meta("parquet_detached", "1")

    @staticmethod
    def _open_backend(db_path: str, backend: str) -> tuple[str, Any]:
        if db_path != ":memory:":
            parent = Path(db_path).resolve().parent
            parent.mkdir(parents=True, exist_ok=True)

        chosen = backend.lower()
        if chosen not in ("auto", "duckdb", "sqlite"):
            raise ValueError(
                f"unsupported backend {backend!r} (expected auto|duckdb|sqlite)"
            )

        if chosen in ("auto", "duckdb"):
            try:
                import duckdb  # type: ignore[import-not-found]

                return ("duckdb", duckdb.connect(db_path))
            except ImportError:
                if chosen == "duckdb":
                    raise RuntimeError(
                        "backend='duckdb' requested but 'duckdb' is not installed; "
                        "install with `pip install duckdb` or pass `--backend sqlite`"
                    )

        conn = sqlite3.connect(db_path, isolation_level=None)
        try:
            conn.execute("PRAGMA busy_timeout = 0")
            if db_path != ":memory:":
                # Acquire OS inode-level exclusive lock on the database file itself (immune to
                # hard-link / symlink aliases in addition to the sibling writer lockfile!).
                conn.execute("PRAGMA locking_mode = EXCLUSIVE")
            conn.execute("PRAGMA journal_mode = WAL")
            conn.execute("PRAGMA synchronous = FULL")
        except sqlite3.OperationalError as exc:
            conn.close()
            if "locked" in str(exc).lower():
                raise ChainMismatchError(
                    f"database {db_path} is already locked by another active writer"
                ) from exc
            raise
        except Exception:
            conn.close()
            raise
        return ("sqlite", conn)

    def _begin(self) -> None:
        if self.backend_name == "sqlite":
            self._conn.execute("BEGIN IMMEDIATE")
        else:
            self._conn.execute("BEGIN TRANSACTION")

    def _commit(self) -> None:
        self._conn.execute("COMMIT")

    def _rollback(self) -> None:
        try:
            self._conn.execute("ROLLBACK")
        except Exception:
            pass

    def _init_schema(self) -> None:
        self._begin()
        try:
            for ddl in SCHEMA_DDL:
                self._conn.execute(ddl)
            self._set_meta("schema_version", "1")
            self._commit()
        except Exception:
            self._rollback()
            raise

    def _ensure_db_instance_id(self) -> str:
        self._begin()
        try:
            existing = self._get_meta("db_instance_id")
            if existing is None:
                existing = str(uuid.uuid4())
                self._set_meta("db_instance_id", existing)
            self._commit()
            return existing
        except Exception:
            self._rollback()
            raise

    def close(self) -> None:
        try:
            if self.parquet is not None:
                self.parquet.close()
        finally:
            try:
                self._conn.close()
            finally:
                self._release_db_writer_lock()

    def execute_query(self, sql: str, params: Sequence[Any] = ()) -> list[tuple[Any, ...]]:
        cur = self._conn.execute(sql, list(params))
        return list(cur.fetchall())

    def fetch_table_rows_for_block(
        self, table: str, block_number: int
    ) -> tuple[list[str], list[tuple[Any, ...]]]:
        if table not in EXPORT_TABLES:
            raise ValueError(f"unsupported export table: {table}")
        cur = self._conn.execute(
            f"SELECT * FROM {table} WHERE block_number = ?", [block_number]
        )
        cols = [d[0] for d in cur.description]
        rows = list(cur.fetchall())
        return (cols, rows)

    def _get_meta(self, key: str) -> str | None:
        rows = self.execute_query("SELECT value FROM indexer_meta WHERE key = ?", [key])
        return None if not rows else str(rows[0][0])

    def _set_meta(self, key: str, value: str) -> None:
        self._conn.execute(
            "INSERT INTO indexer_meta (key, value) VALUES (?, ?) "
            "ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [key, value],
        )

    def _delete_meta(self, key: str) -> None:
        self._conn.execute("DELETE FROM indexer_meta WHERE key = ?", [key])

    def get_chain_id(self) -> int | None:
        raw = self._get_meta("chain_id")
        return None if raw is None else int(raw)

    def ensure_chain_id(self, chain_id: int) -> None:
        """Atomically verify or pin ``chain_id`` inside a write transaction (race-free)."""
        self._begin()
        try:
            self._assert_parquet_fence()
            raw = self._get_meta("chain_id")
            if raw is not None:
                existing = int(raw)
                if existing != chain_id:
                    raise ChainMismatchError(
                        f"database chain_id={existing} does not match stream chainId={chain_id}"
                    )
            else:
                self._set_meta("chain_id", str(chain_id))
            self._commit()
        except Exception:
            self._rollback()
            raise

        if self.parquet is not None:
            self.parquet.verify_or_claim_owner(chain_id=chain_id)

    def get_head(self) -> tuple[int, str] | None:
        """Return the authoritative canonical tip ``(block_number, block_hash)``.

        Prioritizes ``indexer_meta`` (which is updated atomically inside every commit and
        reorg transaction, including shortening reorgs across gaps or below all stored rows),
        falling back to the highest row in ``blocks`` if metadata is absent.
        """
        meta_num = self._get_meta("head_block_number")
        meta_hash = self._get_meta("head_block_hash")
        if meta_num is not None and meta_hash is not None:
            return (int(meta_num), meta_hash)
        rows = self.execute_query(
            "SELECT block_number, block_hash FROM blocks ORDER BY block_number DESC LIMIT 1"
        )
        if rows:
            return (int(rows[0][0]), str(rows[0][1]))
        return None

    def get_pending_from_block(self) -> int | None:
        raw = self._get_meta("pending_from_block")
        return None if raw is None else int(raw)

    def set_pending_from_block(self, block_number: int) -> None:
        """Persist the initial live subscription boundary before the first block arrives."""
        self._begin()
        try:
            self._assert_parquet_fence()
            if self.get_head() is None and self._get_meta("pending_from_block") is None:
                self._set_meta("pending_from_block", str(block_number))
            self._commit()
        except Exception:
            self._rollback()
            raise

    def get_known_block_hash(self, block_number: int) -> str | None:
        """Look up the stored canonical hash at ``block_number`` from ``blocks`` OR metadata head."""
        rows = self.execute_query(
            "SELECT block_hash FROM blocks WHERE block_number = ?", [block_number]
        )
        if rows:
            return str(rows[0][0])
        head = self.get_head()
        if head is not None and head[0] == block_number:
            return head[1]
        return None

    def get_block_hash(self, block_number: int) -> str | None:
        rows = self.execute_query(
            "SELECT block_hash FROM blocks WHERE block_number = ?", [block_number]
        )
        return None if not rows else str(rows[0][0])

    def _enqueue_parquet_op(self, op: str, block_number: int) -> None:
        if self.parquet is None or self._bound_parquet_dir is None:
            return
        self._assert_parquet_fence()
        next_id = int(
            self.execute_query("SELECT COALESCE(MAX(id), 0) + 1 FROM parquet_outbox")[0][0]
        )
        self._conn.execute(
            "INSERT INTO parquet_outbox (id, parquet_dir, op, block_number) VALUES (?, ?, ?, ?)",
            [next_id, self._bound_parquet_dir, op, block_number],
        )

    def reconcile_parquet(self) -> int:
        """Drain all pending ``parquet_outbox`` items for this bound destination idempotently."""
        if self.parquet is None or self._bound_parquet_dir is None:
            return 0
        self._begin()
        try:
            self._assert_parquet_fence()
            rows = self.execute_query(
                "SELECT id, parquet_dir, op, block_number FROM parquet_outbox ORDER BY id ASC"
            )
            self._commit()
        except Exception:
            self._rollback()
            raise

        processed = 0
        for row_id, item_dir, op, blk_num in rows:
            if str(item_dir) != self._bound_parquet_dir:
                raise ChainMismatchError(
                    f"parquet_outbox item #{row_id} belongs to {item_dir!r}, "
                    f"not {self._bound_parquet_dir!r}"
                )
            row_id_int = int(row_id)
            blk_int = int(blk_num)
            if op == "rollback_above":
                self.parquet.rollback_above(blk_int)
            elif op == "export_block":
                if self.get_block_hash(blk_int) is not None:
                    self.parquet.export_block(self, blk_int)
            else:
                raise StreamProtocolError(f"unknown parquet_outbox op {op!r}")
            self._begin()
            try:
                self._assert_parquet_fence()
                self._conn.execute(
                    "DELETE FROM parquet_outbox WHERE id = ? AND parquet_dir = ?",
                    [row_id_int, self._bound_parquet_dir],
                )
                self._commit()
            except Exception:
                self._rollback()
                raise
            processed += 1
        return processed

    def _delete_above(self, block_number: int) -> None:
        for table in (
            "storage_diffs",
            "state_diffs",
            "erc20_transfers",
            "logs",
            "transactions",
            "blocks",
        ):
            self._conn.execute(
                f"DELETE FROM {table} WHERE block_number > ?", [block_number]
            )

    def _insert_block(self, blk: dict[str, Any]) -> None:
        self._conn.execute(
            """
            INSERT INTO blocks (
                block_number, block_hash, parent_hash, state_root, receipts_root,
                timestamp, gas_limit, gas_used, base_fee_per_gas, coinbase,
                transaction_count, state_diffs_available
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            blk["block_row"],
        )
        if blk["transactions"]:
            self._conn.executemany(
                """
                INSERT INTO transactions (
                    block_number, block_hash, tx_index, tx_hash,
                    succeeded, cumulative_gas_used, gas_used, log_count
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                """,
                blk["transactions"],
            )
        if blk["logs"]:
            self._conn.executemany(
                """
                INSERT INTO logs (
                    block_number, block_hash, tx_index, tx_hash, log_index,
                    address, topic0, topic1, topic2, topic3, topics_json, data
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                blk["logs"],
            )
        if blk["erc20_transfers"]:
            self._conn.executemany(
                """
                INSERT INTO erc20_transfers (
                    block_number, block_hash, tx_index, tx_hash, log_index,
                    token_address, from_address, to_address,
                    amount_hex, amount_dec, amount_approx
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                blk["erc20_transfers"],
            )
        if blk["state_diffs"]:
            self._conn.executemany(
                """
                INSERT INTO state_diffs (
                    block_number, block_hash, diff_index, address,
                    removed, removed_storage, nonce, balance_hex, balance_dec,
                    balance_eth, code_hash, code_bytes_len, code_hex,
                    storage_writes_count
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                blk["state_diffs"],
            )
        if blk["storage_diffs"]:
            self._conn.executemany(
                """
                INSERT INTO storage_diffs (
                    block_number, block_hash, address, slot, value_hex, value_dec
                ) VALUES (?, ?, ?, ?, ?, ?)
                """,
                blk["storage_diffs"],
            )

    def apply_chain_committed(
        self,
        seq: int,
        raw_blocks: Sequence[Any],
        *,
        allow_gap: bool = False,
        expected_initial_block: int | None = None,
        expect_receipts: bool = False,
        expect_logs: bool = False,
        expect_state_diffs: bool = False,
    ) -> list[int]:
        """Atomically apply a ``chain_committed`` event.

        - Skips any leading prefix already stored with matching ``(block_number, block_hash)``
          (making hash-aware overlap replay 100% idempotent).
        - Fails closed on hash conflicts, parentHash mismatches, out-of-order heights, unexpected
          block-number gaps (when ``allow_gap=False``), or an initial block height mismatch when
          ``expected_initial_block`` is set on an empty DB.
        """
        if not raw_blocks:
            raise StreamProtocolError("chain_committed blocks list must be non-empty")
        blocks = [
            parse_stream_block(
                b,
                expect_receipts=expect_receipts,
                expect_logs=expect_logs,
                expect_state_diffs=expect_state_diffs,
            )
            for b in raw_blocks
        ]
        _validate_ascending_blocks(blocks, "chain_committed")

        inserted_numbers: list[int] = []
        self._begin()
        try:
            self._assert_parquet_fence()
            head = self.get_head()
            to_insert: list[dict[str, Any]] = []
            for blk in blocks:
                known_hash = self.get_known_block_hash(blk["number"])
                if known_hash is not None:
                    if known_hash == blk["hash"]:
                        continue
                    raise StreamProtocolError(
                        f"canonical hash conflict at block #{blk['number']}: "
                        f"stored={known_hash} vs committed={blk['hash']} "
                        f"(expected chain_reorged)"
                    )
                to_insert.append(blk)

            if to_insert:
                first = to_insert[0]
                if head is not None:
                    if first["number"] == head[0] + 1:
                        if first["parent_hash"] != head[1]:
                            raise StreamProtocolError(
                                f"parentHash discontinuity at block #{first['number']}: "
                                f"parentHash={first['parent_hash']} != stored head={head[1]}"
                            )
                    elif first["number"] <= head[0]:
                        raise StreamProtocolError(
                            f"out-of-order block #{first['number']} below stored head #{head[0]}"
                        )
                    elif not allow_gap:
                        raise StreamProtocolError(
                            f"unexpected block number gap: stored head #{head[0]} -> committed #{first['number']}"
                        )
                elif expected_initial_block is not None and not allow_gap:
                    if first["number"] != expected_initial_block:
                        raise StreamProtocolError(
                            f"initial block height mismatch: expected #{expected_initial_block}, "
                            f"got #{first['number']}"
                        )

                for blk in to_insert:
                    self._insert_block(blk)
                    self._enqueue_parquet_op("export_block", blk["number"])
                    inserted_numbers.append(blk["number"])
                self._mark_parquet_detached_if_configured()

                new_head = to_insert[-1]
                self._set_meta("head_block_number", str(new_head["number"]))
                self._set_meta("head_block_hash", new_head["hash"])
                self._delete_meta("pending_from_block")

            self._set_meta("last_event_seq", str(seq))
            self._commit()
        except Exception:
            self._rollback()
            raise

        self.reconcile_parquet()
        return inserted_numbers

    def _record_reorg_history_if_new(
        self,
        seq: int,
        anc_num: int,
        anc_hash: str,
        reverted_hashes: Sequence[str],
        committed_hashes: Sequence[str],
    ) -> bool:
        rev_hashes_json = json.dumps(list(reverted_hashes))
        com_hashes_json = json.dumps(list(committed_hashes))
        already = self.execute_query(
            """
            SELECT 1 FROM reorg_history
            WHERE common_ancestor_number = ?
              AND common_ancestor_hash = ?
              AND reverted_hashes_json = ?
              AND committed_hashes_json = ?
            LIMIT 1
            """,
            [anc_num, anc_hash, rev_hashes_json, com_hashes_json],
        )
        if already:
            return False
        prev_reorgs = int(self._get_meta("total_reorgs") or "0")
        self._set_meta("total_reorgs", str(prev_reorgs + 1))
        next_reorg_id = int(
            self.execute_query(
                "SELECT COALESCE(MAX(id), 0) + 1 FROM reorg_history"
            )[0][0]
        )
        self._conn.execute(
            """
            INSERT INTO reorg_history (
                id, seq, common_ancestor_number, common_ancestor_hash,
                reverted_count, committed_count,
                reverted_hashes_json, committed_hashes_json, recorded_at_unix
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            [
                next_reorg_id,
                seq,
                anc_num,
                anc_hash,
                len(reverted_hashes),
                len(committed_hashes),
                rev_hashes_json,
                com_hashes_json,
                time.time(),
            ],
        )
        return True

    def apply_chain_reorged(
        self,
        seq: int,
        common_ancestor_number: int,
        common_ancestor_hash: str,
        raw_reverted: Sequence[Any],
        raw_committed: Sequence[Any],
        *,
        allow_gap: bool = False,
        expected_initial_block: int | None = None,
        expected_live_head: int | None = None,
        expect_receipts: bool = False,
        expect_logs: bool = False,
        expect_state_diffs: bool = False,
    ) -> tuple[int, list[int]]:
        """Atomically validate local anchor, roll back above ``common_ancestor_number``, and apply ``committed``."""
        anc_num = _require_nonneg_int(common_ancestor_number, "commonAncestorNumber")
        anc_hash = _require_hex32(common_ancestor_hash, "commonAncestorHash")

        reverted = [
            parse_stream_block(
                b,
                expect_receipts=expect_receipts,
                expect_logs=expect_logs,
                expect_state_diffs=expect_state_diffs,
            )
            for b in raw_reverted
        ]
        _validate_descending_reverted(reverted, anc_num, anc_hash)

        committed = [
            parse_stream_block(
                b,
                expect_receipts=expect_receipts,
                expect_logs=expect_logs,
                expect_state_diffs=expect_state_diffs,
            )
            for b in raw_committed
        ]
        if committed:
            _validate_ascending_blocks(committed, "chain_reorged.committed")
            if committed[0]["number"] != anc_num + 1:
                raise StreamProtocolError(
                    f"chain_reorged first committed block #{committed[0]['number']} != "
                    f"commonAncestorNumber + 1 ({anc_num + 1})"
                )
            if committed[0]["parent_hash"] != anc_hash:
                raise StreamProtocolError(
                    f"chain_reorged first committed parentHash {committed[0]['parent_hash']} != "
                    f"commonAncestorHash {anc_hash}"
                )

        old_tip_num = reverted[0]["number"]
        reverted_by_num = {b["number"]: b["hash"] for b in reverted}
        committed_by_num = {b["number"]: b["hash"] for b in committed}
        rev_hashes = [b["hash"] for b in reverted]
        com_hashes = [b["hash"] for b in committed]

        inserted_numbers: list[int] = []
        actual_reverted_count = 0
        self._begin()
        try:
            self._assert_parquet_fence()
            head = self.get_head()

            # Unconditionally validate known ancestor hash BEFORE any fast path (fixes P2-A)!
            stored_anc_hash = self.get_known_block_hash(anc_num)
            if stored_anc_hash is not None and stored_anc_hash != anc_hash:
                raise StreamProtocolError(
                    f"chain_reorged commonAncestorHash mismatch at #{anc_num}: "
                    f"stored={stored_anc_hash} vs event={anc_hash}"
                )

            # Empty DB initial-boundary verification:
            # - For live-only subscription at acknowledged `expected_live_head`, the reverted
            #   branch MUST actually revert `expected_live_head` (`anc_num < expected_live_head <= old_tip_num`).
            # - For explicit `--from-block` (`expected_initial_block` without `expected_live_head`),
            #   the reverted or committed range must cover `expected_initial_block`.
            if head is None and not allow_gap:
                if expected_live_head is not None:
                    if not (anc_num < expected_live_head <= old_tip_num):
                        raise StreamProtocolError(
                            f"initial live chain_reorged reverted branch (#{anc_num + 1}..#{old_tip_num}) "
                            f"does not cover acknowledged live head #{expected_live_head}"
                        )
                elif expected_initial_block is not None:
                    max_touched = max(
                        old_tip_num, committed[-1]["number"] if committed else old_tip_num
                    )
                    if not (anc_num < expected_initial_block <= max_touched):
                        raise StreamProtocolError(
                            f"initial chain_reorged does not cover expected initial block "
                            f"#{expected_initial_block} (ancestor=#{anc_num}, max=#{max_touched})"
                        )

            # Check if this exact reorg was ALREADY recorded and applied (idempotent replay).
            already_recorded = bool(
                self.execute_query(
                    """
                    SELECT 1 FROM reorg_history
                    WHERE common_ancestor_number = ?
                      AND common_ancestor_hash = ?
                      AND reverted_hashes_json = ?
                      AND committed_hashes_json = ?
                    LIMIT 1
                    """,
                    [anc_num, anc_hash, json.dumps(rev_hashes), json.dumps(com_hashes)],
                )
            )
            already_applied = False
            if already_recorded and head is not None:
                head_num, head_hash = head
                if committed:
                    if (
                        head_num in committed_by_num
                        and committed_by_num[head_num] == head_hash
                        and all(
                            self.get_known_block_hash(b["number"]) in (None, b["hash"])
                            for b in committed
                        )
                    ):
                        already_applied = True
                elif head_num == anc_num and head_hash == anc_hash:
                    already_applied = True

            if already_applied:
                assert head is not None
                for blk in committed:
                    if blk["number"] > head[0]:
                        self._insert_block(blk)
                        self._enqueue_parquet_op("export_block", blk["number"])
                        inserted_numbers.append(blk["number"])
                if inserted_numbers:
                    new_head = committed[-1]
                    self._set_meta("head_block_number", str(new_head["number"]))
                    self._set_meta("head_block_hash", new_head["hash"])
                    self._mark_parquet_detached_if_configured()
                self._set_meta("last_event_seq", str(seq))
                self._commit()
            else:
                # Strict local-anchor validation (prevents unanchored deletions & silent gaps!).
                if head is not None:
                    head_num, head_hash = head
                    if head_num > old_tip_num:
                        raise StreamProtocolError(
                            f"chain_reorged reverted tip #{old_tip_num} is below stored head "
                            f"#{head_num}; refusing unanchored deletion"
                        )
                    if anc_num > head_num and not allow_gap:
                        raise StreamProtocolError(
                            f"chain_reorged commonAncestorNumber #{anc_num} is ahead of stored "
                            f"head #{head_num}; refusing silent gap"
                        )
                    if head_num > anc_num:
                        expected_rev_hash = reverted_by_num.get(head_num)
                        if expected_rev_hash != head_hash:
                            raise StreamProtocolError(
                                f"chain_reorged anchor mismatch at stored head #{head_num}: "
                                f"stored={head_hash} vs reverted={expected_rev_hash}"
                            )

                for rev in reverted:
                    stored_rev_hash = self.get_known_block_hash(rev["number"])
                    if stored_rev_hash is not None and stored_rev_hash != rev["hash"]:
                        raise StreamProtocolError(
                            f"chain_reorged reverted hash mismatch at #{rev['number']}: "
                            f"stored={stored_rev_hash} vs event={rev['hash']}"
                        )

                self._delete_above(anc_num)
                self._enqueue_parquet_op("rollback_above", anc_num)
                self._mark_parquet_detached_if_configured()
                actual_reverted_count = len(reverted)

                for blk in committed:
                    self._insert_block(blk)
                    self._enqueue_parquet_op("export_block", blk["number"])
                    inserted_numbers.append(blk["number"])

                if committed:
                    new_head_num = committed[-1]["number"]
                    new_head_hash = committed[-1]["hash"]
                else:
                    new_head_num = anc_num
                    new_head_hash = anc_hash

                self._set_meta("head_block_number", str(new_head_num))
                self._set_meta("head_block_hash", new_head_hash)
                self._delete_meta("pending_from_block")
                self._set_meta("last_event_seq", str(seq))
                self._record_reorg_history_if_new(
                    seq, anc_num, anc_hash, rev_hashes, com_hashes
                )
                self._commit()
        except Exception:
            self._rollback()
            raise

        self.reconcile_parquet()
        return (actual_reverted_count, inserted_numbers)

    def apply_replay_batch(
        self,
        raw_events: Sequence[dict[str, Any]],
        *,
        allow_gap: bool = False,
        expected_initial_block: int | None = None,
        expected_replay_head: int | None = None,
        expect_receipts: bool = False,
        expect_logs: bool = False,
        expect_state_diffs: bool = False,
    ) -> tuple[int, int, int, int]:
        """Atomically fold and reconcile a complete advertised ``replayedEvents`` window.

        Tracks every coherent intermediate pre-reorg branch so arbitrary chains of multiple
        historical reorgs (e.g. ``100A -> 100B -> 100C``) reconcile cleanly without false hash
        conflicts (P1-A / P1-01), prevents historical commits in shortening replays from
        resurrecting reverted blocks or duplicating ``reorg_history`` (P1-B), validates known
        ancestors unconditionally (P2-01), and verifies the folded tip matches the acknowledged
        ``headBlockNumber`` (P2-03).

        Returns ``(committed_ev_cnt, reorg_ev_cnt, blocks_inserted_cnt, blocks_reverted_cnt)``.
        """
        if not raw_events:
            return (0, 0, 0, 0)

        replay_chain: dict[int, dict[str, Any]] = {}
        # Evolving authoritative height -> hash map across the replay window (INCLUDES reorg
        # commonAncestor hashes even when that ancestor block itself wasn't emitted in replay_chain,
        # catching contradictory repeated ancestors immediately!).
        canonical_hashes: dict[int, str] = {}
        replay_tip: tuple[int, str] | None = None
        # Coherent pre-reorg intermediate snapshots: (branch_hashes, reorg_record_index)
        pre_reorg_states: list[tuple[dict[int, str], int]] = []
        all_reverted_heights: set[int] = set()
        reorg_records: list[tuple[int, int, str, list[str], list[str], dict[int, str]]] = []
        committed_ev_cnt = 0
        reorg_ev_cnt = 0
        last_seq = 0

        for ev in raw_events:
            ev_type = ev.get("type")
            last_seq = _require_nonneg_int(ev.get("seq"), f"{ev_type}.seq")
            if ev_type == "chain_committed":
                raw_blocks = ev.get("blocks")
                if not isinstance(raw_blocks, list) or not raw_blocks:
                    raise StreamProtocolError("replay chain_committed.blocks must be non-empty list")
                blocks = [
                    parse_stream_block(
                        b,
                        expect_receipts=expect_receipts,
                        expect_logs=expect_logs,
                        expect_state_diffs=expect_state_diffs,
                    )
                    for b in raw_blocks
                ]
                _validate_ascending_blocks(blocks, "replay.chain_committed")
                if replay_tip is not None:
                    if blocks[0]["number"] != replay_tip[0] + 1:
                        raise StreamProtocolError(
                            f"replay chain_committed discontinuity: #{replay_tip[0]} -> #{blocks[0]['number']}"
                        )
                    if blocks[0]["parent_hash"] != replay_tip[1]:
                        raise StreamProtocolError(
                            f"replay chain_committed parentHash mismatch at #{blocks[0]['number']}"
                        )
                elif blocks[0]["number"] > 0:
                    prev_h = blocks[0]["number"] - 1
                    if prev_h in canonical_hashes and canonical_hashes[prev_h] != blocks[0]["parent_hash"]:
                        raise StreamProtocolError(
                            f"replay chain_committed parentHash contradicts ancestor at #{prev_h}"
                        )
                    canonical_hashes[prev_h] = blocks[0]["parent_hash"]
                for b in blocks:
                    replay_chain[b["number"]] = b
                    canonical_hashes[b["number"]] = b["hash"]
                replay_tip = (blocks[-1]["number"], blocks[-1]["hash"])
                committed_ev_cnt += 1

            elif ev_type == "chain_reorged":
                anc_num = _require_nonneg_int(
                    ev.get("commonAncestorNumber"), "replay.commonAncestorNumber"
                )
                anc_hash = _require_hex32(
                    ev.get("commonAncestorHash"), "replay.commonAncestorHash"
                )
                raw_rev = ev.get("reverted")
                raw_com = ev.get("committed")
                if not isinstance(raw_rev, list) or not isinstance(raw_com, list):
                    raise StreamProtocolError("replay chain_reorged reverted/committed must be lists")
                reverted = [
                    parse_stream_block(
                        b,
                        expect_receipts=expect_receipts,
                        expect_logs=expect_logs,
                        expect_state_diffs=expect_state_diffs,
                    )
                    for b in raw_rev
                ]
                _validate_descending_reverted(reverted, anc_num, anc_hash)
                committed = [
                    parse_stream_block(
                        b,
                        expect_receipts=expect_receipts,
                        expect_logs=expect_logs,
                        expect_state_diffs=expect_state_diffs,
                    )
                    for b in raw_com
                ]
                if committed:
                    _validate_ascending_blocks(committed, "replay.chain_reorged.committed")
                    if committed[0]["number"] != anc_num + 1:
                        raise StreamProtocolError(
                            f"replay chain_reorged committed[0] #{committed[0]['number']} != {anc_num + 1}"
                        )
                    if committed[0]["parent_hash"] != anc_hash:
                        raise StreamProtocolError(
                            "replay chain_reorged committed[0] parentHash != commonAncestorHash"
                        )
                if replay_tip is not None:
                    if reverted[0]["number"] != replay_tip[0] or reverted[0]["hash"] != replay_tip[1]:
                        raise StreamProtocolError(
                            f"replay chain_reorged tip mismatch: replay_tip={replay_tip} "
                            f"vs reverted[0]=({reverted[0]['number']}, {reverted[0]['hash']})"
                        )
                # P1-03: Check ancestor AND reverted blocks against the FULL evolving branch
                # (`canonical_hashes`, not just `replay_chain`) so contradictory repeated ancestors
                # fail closed immediately!
                if anc_num in canonical_hashes and canonical_hashes[anc_num] != anc_hash:
                    raise StreamProtocolError(
                        f"replay chain_reorged contradictory ancestor hash at #{anc_num}: "
                        f"earlier={canonical_hashes[anc_num]} vs later={anc_hash}"
                    )
                for r in reverted:
                    if r["number"] in canonical_hashes and canonical_hashes[r["number"]] != r["hash"]:
                        raise StreamProtocolError(
                            f"replay chain_reorged reverted block #{r['number']} contradicts "
                            f"evolving branch ({canonical_hashes[r['number']]} vs {r['hash']})"
                        )

                # Snapshot coherent pre-reorg branch BEFORE mutating canonical_hashes (fixes P1-01!).
                pre_branch: dict[int, str] = {
                    n: h for n, h in canonical_hashes.items() if n <= anc_num
                }
                pre_branch[anc_num] = anc_hash
                for r in reverted:
                    pre_branch[r["number"]] = r["hash"]
                    all_reverted_heights.add(r["number"])
                pre_reorg_states.append((pre_branch, len(reorg_records)))

                for k in [k for k in replay_chain if k > anc_num]:
                    del replay_chain[k]
                for k in [k for k in canonical_hashes if k > anc_num]:
                    del canonical_hashes[k]
                canonical_hashes[anc_num] = anc_hash
                for c in committed:
                    replay_chain[c["number"]] = c
                    canonical_hashes[c["number"]] = c["hash"]
                replay_tip = (
                    (committed[-1]["number"], committed[-1]["hash"])
                    if committed
                    else (anc_num, anc_hash)
                )
                reorg_records.append(
                    (
                        last_seq,
                        anc_num,
                        anc_hash,
                        [b["hash"] for b in reverted],
                        [b["hash"] for b in committed],
                        {b["number"]: b["hash"] for b in reverted},
                    )
                )
                reorg_ev_cnt += 1
            else:
                raise StreamProtocolError(f"unexpected replay event type {ev_type!r}")

        assert replay_tip is not None
        if expected_replay_head is not None and replay_tip[0] != expected_replay_head:
            raise StreamProtocolError(
                f"replay final tip #{replay_tip[0]} != acknowledged headBlockNumber "
                f"#{expected_replay_head}"
            )

        lowest_ancestor: tuple[int, str] | None = None
        for _, r_anc_n, r_anc_h, _, _, _ in reorg_records:
            if lowest_ancestor is None or r_anc_n < lowest_ancestor[0]:
                lowest_ancestor = (r_anc_n, r_anc_h)

        inserted_count = 0
        reverted_count = 0

        self._begin()
        try:
            self._assert_parquet_fence()
            head = self.get_head()

            # Validate ONLY the truly invariant lowest_ancestor (<= every reorg height in the
            # replay) up front; heights strictly above lowest_ancestor may legitimately have been
            # replaced during nested multi-reorg chains (fixes P1-01 while preserving P1-03!).
            if lowest_ancestor is not None:
                stored_low = self.get_known_block_hash(lowest_ancestor[0])
                if stored_low is not None and stored_low != lowest_ancestor[1]:
                    raise StreamProtocolError(
                        f"replay commonAncestorHash mismatch at #{lowest_ancestor[0]}: "
                        f"stored={stored_low} vs replay={lowest_ancestor[1]}"
                    )

            if head is None:
                # Empty DB: verify expected_initial_block if set.
                if expected_initial_block is not None and not allow_gap:
                    if replay_chain:
                        min_n = min(replay_chain)
                        max_n = max(replay_chain)
                        covered = min_n == expected_initial_block or (
                            lowest_ancestor is not None
                            and lowest_ancestor[0] < expected_initial_block <= max_n
                        )
                        if not covered:
                            raise StreamProtocolError(
                                f"initial replay does not cover expected initial block "
                                f"#{expected_initial_block} (got #{min_n}..#{max_n})"
                            )
                    elif lowest_ancestor is None or expected_initial_block not in all_reverted_heights:
                        raise StreamProtocolError(
                            f"initial replay does not cover expected initial block "
                            f"#{expected_initial_block}"
                        )
                for n in sorted(replay_chain):
                    self._insert_block(replay_chain[n])
                    self._enqueue_parquet_op("export_block", n)
                    inserted_count += 1
                self._mark_parquet_detached_if_configured()
                self._set_meta("head_block_number", str(replay_tip[0]))
                self._set_meta("head_block_hash", replay_tip[1])
                self._delete_meta("pending_from_block")
                self._set_meta("last_event_seq", str(last_seq))
                for r_seq, r_anc_n, r_anc_h, r_revs, r_coms, _ in reorg_records:
                    self._record_reorg_history_if_new(r_seq, r_anc_n, r_anc_h, r_revs, r_coms)
                self._commit()
            else:
                head_num, head_hash = head

                # Check if ALL overlapping stored blocks <= head_num match the final canonical_hashes
                # (including every final ancestor hash <= head_num!).
                overlap_matches_canonical = all(
                    self.get_known_block_hash(n) in (None, h)
                    for n, h in canonical_hashes.items()
                    if n <= head_num
                )
                head_on_canonical = False
                if overlap_matches_canonical:
                    if head_num in canonical_hashes and canonical_hashes[head_num] == head_hash:
                        head_on_canonical = True
                    elif head_num == replay_tip[0] and head_hash == replay_tip[1]:
                        head_on_canonical = True
                    elif replay_chain:
                        min_n = min(replay_chain)
                        if min_n == head_num + 1 and replay_chain[min_n]["parent_hash"] == head_hash:
                            head_on_canonical = True
                        elif allow_gap and min_n > head_num:
                            head_on_canonical = True

                if head_on_canonical:
                    # Already on the server's final canonical branch.
                    new_nums = [n for n in sorted(replay_chain) if n > head_num]
                    if new_nums:
                        first_new = new_nums[0]
                        if first_new > 0:
                            prev_stored = self.get_known_block_hash(first_new - 1)
                            if (
                                prev_stored is not None
                                and replay_chain[first_new]["parent_hash"] != prev_stored
                            ):
                                raise StreamProtocolError(
                                    f"replay parentHash discontinuity at #{first_new}: "
                                    f"parentHash={replay_chain[first_new]['parent_hash']} != stored {prev_stored}"
                                )
                    for n in new_nums:
                        self._insert_block(replay_chain[n])
                        self._enqueue_parquet_op("export_block", n)
                        inserted_count += 1
                    if inserted_count > 0:
                        self._mark_parquet_detached_if_configured()
                        self._set_meta("head_block_number", str(replay_tip[0]))
                        self._set_meta("head_block_hash", replay_tip[1])
                    # Record any unseen reorg above head_num (e.g. a reorg replacing 101 while DB
                    # was at 100 — fixes P2-03!).
                    for r_seq, r_anc_n, r_anc_h, r_revs, r_coms, _ in reorg_records:
                        if r_anc_n >= head_num:
                            self._record_reorg_history_if_new(
                                r_seq, r_anc_n, r_anc_h, r_revs, r_coms
                            )
                    self._set_meta("last_event_seq", str(last_seq))
                    self._commit()
                else:
                    # P1-01: Match stored DB against the LATEST coherent pre-reorg intermediate
                    # state in the replay (handles nested multi-reorg chains!).
                    matched_reorg_idx: int | None = None
                    for pre_branch, rec_idx in reversed(pre_reorg_states):
                        if pre_branch.get(head_num) != head_hash:
                            continue
                        if all(
                            self.get_known_block_hash(n) in (None, h)
                            for n, h in pre_branch.items()
                            if n <= head_num
                        ):
                            matched_reorg_idx = rec_idx
                            break

                    if matched_reorg_idx is None:
                        if (
                            lowest_ancestor is not None
                            and head_num == lowest_ancestor[0]
                            and head_hash == lowest_ancestor[1]
                        ):
                            matched_reorg_idx = 0
                        elif lowest_ancestor is not None and allow_gap and head_num < lowest_ancestor[0]:
                            matched_reorg_idx = 0
                        else:
                            raise StreamProtocolError(
                                f"replay anchor mismatch at stored head #{head_num} ({head_hash}): "
                                f"does not match final branch or any coherent pre-reorg state"
                            )

                    tail_reorgs = reorg_records[matched_reorg_idx:]

                    # P1-01 step-by-step historical branch verification: advance through EVERY
                    # reorg in `tail_reorgs`, validating any ancestor or reverted height that has
                    # NOT yet been replaced by an earlier reorg in `tail_reorgs` against stored
                    # canonical hashes (catching contradictory historical ancestors like 100X
                    # before height 100 was ever replaced, while permitting valid nested reorgs!).
                    unreplaced_floor = head_num
                    for _, r_anc_n, r_anc_h, _, _, r_revs_by_num in tail_reorgs:
                        if r_anc_n <= unreplaced_floor:
                            stored_anc = self.get_known_block_hash(r_anc_n)
                            if stored_anc is not None and stored_anc != r_anc_h:
                                raise StreamProtocolError(
                                    f"replay step ancestor mismatch at unreplaced height "
                                    f"#{r_anc_n}: stored={stored_anc} vs replay={r_anc_h}"
                                )
                        for rv_n, rv_h in r_revs_by_num.items():
                            if rv_n <= unreplaced_floor:
                                stored_rv = self.get_known_block_hash(rv_n)
                                if stored_rv is not None and stored_rv != rv_h:
                                    raise StreamProtocolError(
                                        f"replay step reverted block mismatch at unreplaced "
                                        f"height #{rv_n}: stored={stored_rv} vs replay={rv_h}"
                                    )
                        unreplaced_floor = min(unreplaced_floor, r_anc_n)

                    eff_anc_num = min(r[1] for r in tail_reorgs)
                    eff_anc_hash = canonical_hashes[eff_anc_num]
                    stored_eff_anc = self.get_known_block_hash(eff_anc_num)
                    if stored_eff_anc is not None and stored_eff_anc != eff_anc_hash:
                        raise StreamProtocolError(
                            f"replay effective ancestor hash mismatch at #{eff_anc_num}: "
                            f"stored={stored_eff_anc} vs replay={eff_anc_hash}"
                        )
                    for n, h in canonical_hashes.items():
                        if n <= eff_anc_num:
                            stored_c = self.get_known_block_hash(n)
                            if stored_c is not None and stored_c != h:
                                raise StreamProtocolError(
                                    f"replay pre-ancestor hash mismatch at #{n}: "
                                    f"stored={stored_c} vs replay={h}"
                                )

                    self._delete_above(eff_anc_num)
                    self._enqueue_parquet_op("rollback_above", eff_anc_num)
                    self._mark_parquet_detached_if_configured()
                    reverted_count = max(0, head_num - eff_anc_num)

                    ins_nums = [n for n in sorted(replay_chain) if n > eff_anc_num]
                    if ins_nums:
                        first_ins = ins_nums[0]
                        if first_ins > 0:
                            prev_stored = self.get_block_hash(first_ins - 1)
                            if (
                                prev_stored is not None
                                and replay_chain[first_ins]["parent_hash"] != prev_stored
                            ):
                                raise StreamProtocolError(
                                    f"replay post-rollback parentHash discontinuity at #{first_ins}: "
                                    f"parentHash={replay_chain[first_ins]['parent_hash']} != stored {prev_stored}"
                                )
                    for n in ins_nums:
                        self._insert_block(replay_chain[n])
                        self._enqueue_parquet_op("export_block", n)
                        inserted_count += 1

                    # Final post-mutation consistency invariant: metadata head MUST match stored row!
                    tip_row_hash = self.get_block_hash(replay_tip[0])
                    if tip_row_hash is not None and tip_row_hash != replay_tip[1]:
                        raise StreamProtocolError(
                            f"replay final tip #{replay_tip[0]} contradicts stored block row "
                            f"({tip_row_hash} vs {replay_tip[1]})"
                        )

                    self._set_meta("head_block_number", str(replay_tip[0]))
                    self._set_meta("head_block_hash", replay_tip[1])
                    self._delete_meta("pending_from_block")
                    self._set_meta("last_event_seq", str(last_seq))
                    for r_seq, r_anc_n, r_anc_h, r_revs, r_coms, _ in tail_reorgs:
                        self._record_reorg_history_if_new(
                            r_seq, r_anc_n, r_anc_h, r_revs, r_coms
                        )
                    self._commit()
        except Exception:
            self._rollback()
            raise

        self.reconcile_parquet()
        return (committed_ev_cnt, reorg_ev_cnt, inserted_count, reverted_count)

    def record_stream_gap(
        self,
        previous_head_number: int | None,
        earliest_buffered_block: int | None,
        server_head_number: int | None,
        reason: str,
    ) -> None:
        self._begin()
        try:
            self._assert_parquet_fence()
            next_id_rows = self.execute_query(
                "SELECT COALESCE(MAX(id), 0) + 1 FROM stream_gaps"
            )
            next_id = int(next_id_rows[0][0])
            self._conn.execute(
                """
                INSERT INTO stream_gaps (
                    id, previous_head_number, earliest_buffered_block,
                    server_head_number, reason, recorded_at_unix
                ) VALUES (?, ?, ?, ?, ?, ?)
                """,
                [
                    next_id,
                    previous_head_number,
                    earliest_buffered_block,
                    server_head_number,
                    reason,
                    time.time(),
                ],
            )
            self._delete_meta("pending_from_block")
            self._commit()
        except Exception:
            self._rollback()
            raise


class BoundedNdjsonReader:
    """Bounded, O(N)-scanning, signal-interruptible NDJSON frame reader over a Unix socket.

    Enforces ``max_frame_bytes`` incrementally on every chunk (never calling unbounded
    ``readline()``), scans only newly appended bytes for ``\\n``, and discards unterminated
    trailing bytes on EOF per Ethrex Streams v1.
    """

    def __init__(
        self,
        sock: socket.socket,
        *,
        max_frame_bytes: int = MAX_FRAME_BYTES,
        stop_event: threading.Event | None = None,
    ) -> None:
        self._sock = sock
        self._max_frame_bytes = max_frame_bytes
        self._stop_event = stop_event
        self._buf = bytearray()
        self._scan_offset = 0
        self._eof = False

    def read_frame(self, deadline: float | None = None) -> dict[str, Any] | None:
        """Read and parse one ``\\n``-terminated JSON object, or return ``None`` on clean stop/EOF."""
        while True:
            nl_idx = self._buf.find(b"\n", self._scan_offset)
            if nl_idx != -1:
                if nl_idx + 1 > self._max_frame_bytes:
                    raise FrameTooLargeError(
                        f"stream frame exceeded {self._max_frame_bytes} bytes"
                    )
                raw_line = bytes(self._buf[:nl_idx])
                del self._buf[: nl_idx + 1]
                self._scan_offset = 0
                try:
                    text = raw_line.decode("utf-8").strip()
                except UnicodeDecodeError as exc:
                    raise ReconnectableStreamError(f"invalid UTF-8 frame: {exc}") from exc
                if not text:
                    continue
                try:
                    msg = json.loads(text)
                except json.JSONDecodeError as exc:
                    raise ReconnectableStreamError(f"malformed JSON frame: {exc}") from exc
                if not isinstance(msg, dict):
                    raise ReconnectableStreamError("stream frame must be a JSON object")
                return msg

            self._scan_offset = len(self._buf)

            if self._eof:
                if self._buf:
                    # Per Ethrex Streams v1 contract: discard unterminated trailing frame on EOF.
                    self._buf.clear()
                    self._scan_offset = 0
                    raise ReconnectableStreamError(
                        "truncated unterminated frame before EOF; discarding and resyncing"
                    )
                return None

            if len(self._buf) > self._max_frame_bytes:
                raise FrameTooLargeError(
                    f"stream frame exceeded {self._max_frame_bytes} bytes without newline"
                )

            if self._stop_event is not None and self._stop_event.is_set():
                return None

            if deadline is not None and time.monotonic() >= deadline:
                raise ReconnectableStreamError("timed out waiting for stream frame")

            # Read up to 1 byte past max_frame_bytes so we can distinguish an exact-limit
            # unterminated EOF from an over-limit frame without buffering unbounded data.
            max_read = min(
                RECV_CHUNK_BYTES, (self._max_frame_bytes + 1) - len(self._buf)
            )
            try:
                chunk = self._sock.recv(max(1, max_read))
            except socket.timeout:
                continue
            except OSError as exc:
                if self._stop_event is not None and self._stop_event.is_set():
                    return None
                raise ReconnectableStreamError(f"socket recv error: {exc}") from exc

            if not chunk:
                self._eof = True
                continue
            self._buf.extend(chunk)


def _validate_subscribed_ack(
    ack: dict[str, Any], *, requested_from_block: int | None
) -> tuple[int, int, int, int, int]:
    """Validate all required fields of an Ethrex Streams v1 ``subscribed`` ack."""
    version = _require_nonneg_int(ack.get("version"), "subscribed.version")
    if version != STREAM_PROTOCOL_VERSION:
        raise StreamProtocolError(
            f"unsupported Ethrex Streams protocol version v{version} "
            f"(expected v{STREAM_PROTOCOL_VERSION})"
        )
    chain_id = _require_nonneg_int(ack.get("chainId"), "subscribed.chainId")
    subscriber_id = _require_nonneg_int(ack.get("subscriberId"), "subscribed.subscriberId")
    head_block_num = _require_nonneg_int(
        ack.get("headBlockNumber"), "subscribed.headBlockNumber"
    )
    buffer_blocks = _require_nonneg_int(
        ack.get("bufferBlocks"), "subscribed.bufferBlocks", max_val=4096
    )
    if buffer_blocks < 1:
        raise StreamProtocolError("subscribed.bufferBlocks must be >= 1")
    replayed_events = _require_nonneg_int(
        ack.get("replayedEvents"), "subscribed.replayedEvents"
    )
    if requested_from_block is None and replayed_events != 0:
        raise StreamProtocolError(
            f"live-only subscription must have replayedEvents=0, got {replayed_events}"
        )
    if (
        requested_from_block is not None
        and requested_from_block <= head_block_num
        and replayed_events == 0
    ):
        raise StreamProtocolError(
            f"subscription fromBlock={requested_from_block} <= headBlockNumber={head_block_num} "
            f"returned replayedEvents=0"
        )
    if replayed_events > buffer_blocks:
        raise StreamProtocolError(
            f"subscribed.replayedEvents ({replayed_events}) > bufferBlocks ({buffer_blocks})"
        )
    return (chain_id, subscriber_id, head_block_num, buffer_blocks, replayed_events)


class EthrexStreamIndexer:
    """Reorg-aware, hash-verified, auto-reconnecting Ethrex Streams indexer."""

    def __init__(
        self,
        config: IndexerConfig,
        store: AnalyticsStore,
        stop_event: threading.Event | None = None,
    ) -> None:
        self.config = config
        self.store = store
        self.stop_event = stop_event or threading.Event()
        self.stats = IndexerStats()

    def _log(self, msg: str) -> None:
        if not self.config.quiet:
            print(msg, file=sys.stderr, flush=True)

    def _determine_from_block(
        self, *, force_live: bool, override_from_block: int | None
    ) -> int | None:
        if force_live:
            return None
        if override_from_block is not None:
            return override_from_block
        head = self.store.get_head()
        if head is not None:
            # Overlap by 1 block (`head_number`, NOT `head_number + 1`) so an offline
            # same-height reorg (100A -> 100B) is replayed and reconciled atomically instead
            # of silently skipped by the server's `head + 1` live-only shortcut!
            return head[0]
        pending = self.store.get_pending_from_block()
        if pending is not None:
            return pending
        return self.config.from_block

    def _run_single_session(
        self,
        *,
        from_block: int | None,
        remaining_events: int | None,
        allow_initial_gap: bool = False,
    ) -> int:
        handshake: dict[str, Any] = {
            "type": "subscribe",
            "includeReceipts": self.config.include_receipts,
            "includeLogs": self.config.include_logs,
            "includeStateDiffs": self.config.include_state_diffs,
        }
        if from_block is not None:
            handshake["fromBlock"] = from_block

        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(self.config.socket_timeout_secs)
            try:
                sock.connect(self.config.socket_path)
                sock.sendall((json.dumps(handshake) + "\n").encode("utf-8"))
            except OSError as exc:
                raise ReconnectableStreamError(
                    f"failed to connect/handshake on {self.config.socket_path}: {exc}"
                ) from exc

            reader = BoundedNdjsonReader(
                sock,
                max_frame_bytes=self.config.max_frame_bytes,
                stop_event=self.stop_event,
            )

            ack_deadline = time.monotonic() + self.config.handshake_timeout_secs
            ack = reader.read_frame(deadline=ack_deadline)
            if ack is None:
                if self.stop_event.is_set():
                    return 0
                raise ReconnectableStreamError("stream closed before subscribed ack")

            ack_type = ack.get("type")
            if ack_type == "error":
                code = str(ack.get("code", "unknown"))
                message = str(ack.get("message", ""))
                if code == "from_block_out_of_range":
                    raise OutOfRangeGapError(
                        f"fromBlock={from_block} out of range: {message}",
                        earliest_buffered_block=ack.get("earliestBufferedBlock"),
                        head_block_number=ack.get("headBlockNumber"),
                    )
                if code in TRANSIENT_STREAM_ERROR_CODES:
                    raise ReconnectableStreamError(
                        f"transient stream error ({code}): {message}"
                    )
                raise StreamProtocolError(f"stream error ({code}): {message}")

            if ack_type != "subscribed":
                raise ReconnectableStreamError(
                    f"expected subscribed ack, got type={ack_type!r}"
                )

            (
                chain_id,
                subscriber_id,
                server_head_num,
                buffer_blocks,
                replayed_events,
            ) = _validate_subscribed_ack(ack, requested_from_block=from_block)
            self.store.ensure_chain_id(chain_id)

            # Detect a 1-block offline shortening reorg (e.g. stored head 101 while server
            # shortened to 100 -> `fromBlock=101 == server_head + 1` returns replayedEvents=0!).
            stored_head = self.store.get_head()
            if (
                stored_head is not None
                and server_head_num < stored_head[0]
                and replayed_events == 0
                and from_block is not None
                and from_block > server_head_num
            ):
                raise _ShorteningReorgProbeNeeded(server_head_num)

            # Retain initial boundary on empty DB BEFORE consuming events so a disconnect before
            # the very first event never silently drops blocks produced while offline!
            expected_initial_block: int | None = None
            expected_live_head: int | None = None
            if self.store.get_head() is None:
                if from_block is not None:
                    expected_initial_block = from_block
                    self.store.set_pending_from_block(from_block)
                else:
                    expected_initial_block = server_head_num + 1
                    expected_live_head = server_head_num
                    self.store.set_pending_from_block(server_head_num + 1)

            self._log(
                f"[streams] subscribed v{STREAM_PROTOCOL_VERSION} chainId={chain_id} "
                f"subscriberId={subscriber_id} head={server_head_num} "
                f"replayed={replayed_events} bufferBlocks={buffer_blocks} "
                f"backend={self.store.backend_name}"
            )

            last_seq: int | None = None
            events_processed = 0

            # Atomically read & reconcile the complete advertised `replayedEvents` window in ONE
            # SQL transaction so historical prefixes never raise false hash conflicts (P1-A) or
            # resurrect reverted blocks / duplicate reorg_history rows (P1-B)!
            if replayed_events > 0:
                replay_frames: list[dict[str, Any]] = []
                while len(replay_frames) < replayed_events:
                    if self.stop_event.is_set():
                        return 0
                    msg = reader.read_frame()
                    if msg is None:
                        if self.stop_event.is_set():
                            return 0
                        raise ReconnectableStreamError(
                            f"stream closed mid-replay ({len(replay_frames)}/{replayed_events} events)"
                        )
                    mtype = msg.get("type")
                    if mtype == "lagged":
                        reason = str(msg.get("reason", "subscriber lagged"))
                        self.stats = IndexerStats(
                            committed_events=self.stats.committed_events,
                            reorg_events=self.stats.reorg_events,
                            blocks_indexed=self.stats.blocks_indexed,
                            blocks_reverted=self.stats.blocks_reverted,
                            reconnects=self.stats.reconnects,
                            lagged_events=self.stats.lagged_events + 1,
                        )
                        raise LaggedReconnectError(reason, msg.get("headBlockNumber"))
                    if mtype == "error":
                        code = str(msg.get("code", "unknown"))
                        message = str(msg.get("message", ""))
                        if code in TRANSIENT_STREAM_ERROR_CODES:
                            raise ReconnectableStreamError(
                                f"transient stream error ({code}): {message}"
                            )
                        raise StreamProtocolError(f"stream error ({code}): {message}")
                    if mtype not in ("chain_committed", "chain_reorged"):
                        raise ReconnectableStreamError(
                            f"unexpected message type {mtype!r} during replay"
                        )
                    seq = _require_nonneg_int(msg.get("seq"), f"{mtype}.seq")
                    if last_seq is not None and seq != last_seq + 1:
                        raise ReconnectableStreamError(
                            f"sequence gap during replay: expected seq={last_seq + 1}, got seq={seq}"
                        )
                    last_seq = seq
                    replay_frames.append(msg)

                c_cnt, r_cnt, ins_cnt, rev_cnt = self.store.apply_replay_batch(
                    replay_frames,
                    allow_gap=allow_initial_gap,
                    expected_initial_block=expected_initial_block,
                    expected_replay_head=server_head_num,
                    expect_receipts=self.config.include_receipts,
                    expect_logs=self.config.include_logs,
                    expect_state_diffs=self.config.include_state_diffs,
                )
                events_processed += c_cnt + r_cnt
                self.stats = IndexerStats(
                    committed_events=self.stats.committed_events + c_cnt,
                    reorg_events=self.stats.reorg_events + r_cnt,
                    blocks_indexed=self.stats.blocks_indexed + ins_cnt,
                    blocks_reverted=self.stats.blocks_reverted + rev_cnt,
                    reconnects=self.stats.reconnects,
                    lagged_events=self.stats.lagged_events,
                )
                self._log(
                    f"[replay] reconciled {replayed_events} event(s): "
                    f"inserted={ins_cnt} reverted={rev_cnt}"
                )

            while not self.stop_event.is_set():
                if remaining_events is not None and events_processed >= remaining_events:
                    return events_processed

                msg = reader.read_frame()
                if msg is None:
                    if self.stop_event.is_set():
                        return events_processed
                    raise ReconnectableStreamError("stream closed unexpectedly (EOF)")

                msg_type = msg.get("type")
                if msg_type == "chain_committed":
                    seq = _require_nonneg_int(msg.get("seq"), "chain_committed.seq")
                    if last_seq is not None and seq != last_seq + 1:
                        raise ReconnectableStreamError(
                            f"sequence gap: expected seq={last_seq + 1}, got seq={seq}"
                        )
                    blocks = msg.get("blocks")
                    if not isinstance(blocks, list):
                        raise StreamProtocolError("chain_committed.blocks must be a list")
                    inserted = self.store.apply_chain_committed(
                        seq,
                        blocks,
                        allow_gap=allow_initial_gap and events_processed == 0,
                        expected_initial_block=(
                            expected_initial_block if events_processed == 0 else None
                        ),
                        expect_receipts=self.config.include_receipts,
                        expect_logs=self.config.include_logs,
                        expect_state_diffs=self.config.include_state_diffs,
                    )
                    last_seq = seq
                    events_processed += 1
                    self.stats = IndexerStats(
                        committed_events=self.stats.committed_events + 1,
                        reorg_events=self.stats.reorg_events,
                        blocks_indexed=self.stats.blocks_indexed + len(inserted),
                        blocks_reverted=self.stats.blocks_reverted,
                        reconnects=self.stats.reconnects,
                        lagged_events=self.stats.lagged_events,
                    )
                    if inserted:
                        self._log(
                            f"[commit seq={seq}] indexed blocks #{inserted[0]}..#{inserted[-1]} "
                            f"({len(inserted)} block(s))"
                        )

                elif msg_type == "chain_reorged":
                    seq = _require_nonneg_int(msg.get("seq"), "chain_reorged.seq")
                    if last_seq is not None and seq != last_seq + 1:
                        raise ReconnectableStreamError(
                            f"sequence gap: expected seq={last_seq + 1}, got seq={seq}"
                        )
                    reverted = msg.get("reverted")
                    committed = msg.get("committed")
                    if not isinstance(reverted, list) or not isinstance(committed, list):
                        raise StreamProtocolError(
                            "chain_reorged reverted and committed must be lists"
                        )
                    rev_cnt, ins_nums = self.store.apply_chain_reorged(
                        seq,
                        msg.get("commonAncestorNumber"),  # type: ignore[arg-type]
                        msg.get("commonAncestorHash"),  # type: ignore[arg-type]
                        reverted,
                        committed,
                        allow_gap=allow_initial_gap and events_processed == 0,
                        expected_initial_block=(
                            expected_initial_block if events_processed == 0 else None
                        ),
                        expected_live_head=(
                            expected_live_head if events_processed == 0 else None
                        ),
                        expect_receipts=self.config.include_receipts,
                        expect_logs=self.config.include_logs,
                        expect_state_diffs=self.config.include_state_diffs,
                    )
                    last_seq = seq
                    events_processed += 1
                    self.stats = IndexerStats(
                        committed_events=self.stats.committed_events,
                        reorg_events=self.stats.reorg_events + 1,
                        blocks_indexed=self.stats.blocks_indexed + len(ins_nums),
                        blocks_reverted=self.stats.blocks_reverted + rev_cnt,
                        reconnects=self.stats.reconnects,
                        lagged_events=self.stats.lagged_events,
                    )
                    self._log(
                        f"[REORG seq={seq}] ancestor=#{msg.get('commonAncestorNumber')} "
                        f"reverted={rev_cnt} committed={len(ins_nums)}"
                    )

                elif msg_type == "lagged":
                    reason = str(msg.get("reason", "subscriber lagged"))
                    self.stats = IndexerStats(
                        committed_events=self.stats.committed_events,
                        reorg_events=self.stats.reorg_events,
                        blocks_indexed=self.stats.blocks_indexed,
                        blocks_reverted=self.stats.blocks_reverted,
                        reconnects=self.stats.reconnects,
                        lagged_events=self.stats.lagged_events + 1,
                    )
                    raise LaggedReconnectError(reason, msg.get("headBlockNumber"))

                elif msg_type == "error":
                    code = str(msg.get("code", "unknown"))
                    message = str(msg.get("message", ""))
                    if code in TRANSIENT_STREAM_ERROR_CODES:
                        raise ReconnectableStreamError(
                            f"transient stream error ({code}): {message}"
                        )
                    raise StreamProtocolError(f"stream error ({code}): {message}")

                else:
                    raise ReconnectableStreamError(
                        f"unexpected message type {msg_type!r}"
                    )

            return events_processed

    def run(self) -> IndexerStats:
        max_backoff_ms = max(10, self.config.reconnect_max_ms)
        base_backoff_ms = min(max_backoff_ms, max(10, self.config.reconnect_base_ms))
        backoff_ms = base_backoff_ms
        consecutive_reconnects = 0
        force_live_once = False
        override_from_block: int | None = None
        probed_reorg_recovery = False

        while not self.stop_event.is_set():
            total_events = self.stats.committed_events + self.stats.reorg_events
            remaining = (
                None
                if self.config.max_events is None
                else max(0, self.config.max_events - total_events)
            )
            if remaining == 0:
                break

            from_block = self._determine_from_block(
                force_live=force_live_once,
                override_from_block=override_from_block,
            )
            active_override = override_from_block
            allow_gap_now = force_live_once
            force_live_once = False
            override_from_block = None
            events_before = total_events

            try:
                self._run_single_session(
                    from_block=from_block,
                    remaining_events=remaining,
                    allow_initial_gap=allow_gap_now,
                )
                total_events = self.stats.committed_events + self.stats.reorg_events
                if total_events > events_before:
                    backoff_ms = base_backoff_ms
                    consecutive_reconnects = 0
                    probed_reorg_recovery = False
                elif active_override is not None:
                    # Preserve shortening-reorg probe override across transient errors (P2-C)!
                    override_from_block = active_override
                if self.config.max_events is not None and total_events >= self.config.max_events:
                    break
            except _ShorteningReorgProbeNeeded as probe_exc:
                if not probed_reorg_recovery:
                    probed_reorg_recovery = True
                    override_from_block = probe_exc.server_head_number
                    self._log(
                        f"[streams] detected offline shortening reorg (server head "
                        f"#{probe_exc.server_head_number}); probing fromBlock={override_from_block}"
                    )
                    continue
                raise StreamProtocolError(
                    f"unable to reconcile offline shortening reorg to server head "
                    f"#{probe_exc.server_head_number}"
                ) from probe_exc
            except OutOfRangeGapError as exc:
                head = self.store.get_head()
                # Case A: Offline shortening reorg left our stored head strictly AHEAD of server
                # head! Probe once at `max(earliestBufferedBlock, server_head)` (or `earliest`
                # if available) so the server replays the shortening `chain_reorged` event!
                if (
                    not probed_reorg_recovery
                    and head is not None
                    and from_block == head[0]
                    and isinstance(exc.head_block_number, int)
                    and exc.head_block_number < head[0]
                ):
                    probe = exc.head_block_number
                    if (
                        isinstance(exc.earliest_buffered_block, int)
                        and exc.earliest_buffered_block > probe
                    ):
                        probe = exc.earliest_buffered_block
                    probed_reorg_recovery = True
                    override_from_block = probe
                    self._log(
                        f"[streams] stored head #{head[0]} > server head #{exc.head_block_number}; "
                        f"probing fromBlock={probe} to reconcile offline shortening reorg"
                    )
                    continue

                # Case B: Exact ring-buffer boundary — stored head N fell 1 block behind
                # `earliestBufferedBlock == N + 1`. Retry once at `N + 1` (parentHash check on
                # block N + 1 still cryptographically verifies our stored head N!).
                if (
                    not probed_reorg_recovery
                    and head is not None
                    and from_block == head[0]
                    and isinstance(exc.earliest_buffered_block, int)
                    and exc.earliest_buffered_block == head[0] + 1
                ):
                    probed_reorg_recovery = True
                    override_from_block = head[0] + 1
                    continue

                if self.config.on_gap == "live":
                    self.store.record_stream_gap(
                        previous_head_number=None if head is None else head[0],
                        earliest_buffered_block=exc.earliest_buffered_block,
                        server_head_number=exc.head_block_number,
                        reason=str(exc),
                    )
                    self._log(
                        f"[streams] gap recorded ({exc}); resubscribing live per --on-gap=live"
                    )
                    force_live_once = True
                    probed_reorg_recovery = False
                    continue
                raise
            except (LaggedReconnectError, ReconnectableStreamError) as exc:
                if self.stop_event.is_set():
                    break
                total_events = self.stats.committed_events + self.stats.reorg_events
                if total_events > events_before:
                    backoff_ms = base_backoff_ms
                    consecutive_reconnects = 0
                    probed_reorg_recovery = False
                elif active_override is not None:
                    # Preserve shortening-reorg probe override across transient errors (P2-C)!
                    override_from_block = active_override
                if self.config.max_events is not None and total_events >= self.config.max_events:
                    break
                if (
                    self.config.max_reconnects > 0
                    and consecutive_reconnects >= self.config.max_reconnects
                ):
                    raise
                consecutive_reconnects += 1
                self.stats = IndexerStats(
                    committed_events=self.stats.committed_events,
                    reorg_events=self.stats.reorg_events,
                    blocks_indexed=self.stats.blocks_indexed,
                    blocks_reverted=self.stats.blocks_reverted,
                    reconnects=self.stats.reconnects + 1,
                    lagged_events=self.stats.lagged_events,
                )
                self._log(
                    f"[streams] {exc}; reconnecting in {backoff_ms} ms "
                    f"(attempt {consecutive_reconnects})"
                )
                self.stop_event.wait(backoff_ms / 1000.0)
                backoff_ms = min(max_backoff_ms, backoff_ms * 2)

        return self.stats


def parse_args(argv: Sequence[str] | None = None) -> IndexerConfig:
    parser = argparse.ArgumentParser(
        description=(
            "Local Dune Analytics in 1 Command: stream live Ethereum blocks, logs, "
            "ERC-20 transfers, and exact state diffs from `ethrex --stream.enabled` "
            "into DuckDB / SQLite / Parquet with atomic reorg rollbacks."
        )
    )
    parser.add_argument(
        "--socket",
        required=True,
        help="Path to the Ethrex Streams Unix domain socket (e.g. /var/lib/ethrex/mainnet/ethrex-stream.sock).",
    )
    parser.add_argument(
        "--db",
        default="./ethrex-analytics.duckdb",
        help="Path to DuckDB (or SQLite) database file (default: ./ethrex-analytics.duckdb).",
    )
    parser.add_argument(
        "--sqlite",
        action="store_true",
        help="Shortcut for --backend sqlite (stdlib-only, zero pip dependencies).",
    )
    parser.add_argument(
        "--backend",
        choices=("auto", "duckdb", "sqlite"),
        default="auto",
        help="Storage engine: 'auto' prefers DuckDB when installed and falls back to SQLite (default: auto).",
    )
    parser.add_argument(
        "--parquet-dir",
        default=None,
        help="Optional output directory for reorg-safe per-block partitioned Parquet files.",
    )
    parser.add_argument(
        "--from-block",
        type=int,
        default=None,
        help="Initial block number to replay if the DB is empty (ignored once DB has a saved cursor).",
    )
    parser.add_argument(
        "--no-receipts",
        action="store_true",
        help="Omit per-transaction receipts from the stream subscription.",
    )
    parser.add_argument(
        "--no-logs",
        action="store_true",
        help="Omit event logs (and ERC-20 transfer decoding) from the stream subscription.",
    )
    parser.add_argument(
        "--no-state-diffs",
        action="store_true",
        help="Omit post-execution account/storage state diffs from the stream subscription.",
    )
    parser.add_argument(
        "--on-gap",
        choices=("fail", "live"),
        default="fail",
        help="Behavior if saved cursor fell behind server replay buffer: 'fail' (default) or 'live' (record gap & resume live).",
    )
    parser.add_argument(
        "--reconnect-base-ms",
        type=int,
        default=250,
        help="Initial reconnect backoff in milliseconds (default: 250).",
    )
    parser.add_argument(
        "--reconnect-max-ms",
        type=int,
        default=5000,
        help="Maximum reconnect backoff in milliseconds (default: 5000).",
    )
    parser.add_argument(
        "--max-reconnects",
        type=int,
        default=0,
        help="Maximum consecutive reconnect attempts before exiting (0 = unlimited, default: 0).",
    )
    parser.add_argument(
        "--max-events",
        type=int,
        default=None,
        help=(
            "Stop cleanly after processing at least N chain events "
            "(an advertised replay batch is always reconciled atomically as a unit)."
        ),
    )
    parser.add_argument(
        "--quiet",
        action="store_true",
        help="Suppress progress logs on stderr.",
    )
    ns = parser.parse_args(argv)
    if ns.from_block is not None and (ns.from_block < 0 or ns.from_block > MAX_SQL_INT64):
        parser.error(f"--from-block must be in 0..={MAX_SQL_INT64}")
    if ns.max_events is not None and ns.max_events < 1:
        parser.error("--max-events must be >= 1")
    if ns.reconnect_base_ms < 1 or ns.reconnect_max_ms < 1:
        parser.error("--reconnect-base-ms and --reconnect-max-ms must be >= 1")
    if ns.max_reconnects < 0:
        parser.error("--max-reconnects must be >= 0")

    backend = "sqlite" if ns.sqlite else ns.backend
    return IndexerConfig(
        socket_path=ns.socket,
        db_path=ns.db,
        backend=backend,
        parquet_dir=ns.parquet_dir,
        from_block=ns.from_block,
        include_receipts=not ns.no_receipts,
        include_logs=not ns.no_logs,
        include_state_diffs=not ns.no_state_diffs,
        on_gap=ns.on_gap,
        reconnect_base_ms=ns.reconnect_base_ms,
        reconnect_max_ms=ns.reconnect_max_ms,
        max_reconnects=ns.max_reconnects,
        max_events=ns.max_events,
        quiet=ns.quiet,
    )


def main(argv: Sequence[str] | None = None) -> int:
    config = parse_args(argv)
    stop_event = threading.Event()

    def _handle_signal(signum: int, _frame: Any) -> None:
        stop_event.set()

    store = AnalyticsStore(
        config.db_path, backend=config.backend, parquet_dir=config.parquet_dir
    )
    prev_sigint = signal.signal(signal.SIGINT, _handle_signal)
    prev_sigterm = signal.signal(signal.SIGTERM, _handle_signal)
    try:
        indexer = EthrexStreamIndexer(config, store, stop_event=stop_event)
        indexer.run()
        return 0
    except StreamProtocolError as exc:
        print(f"[ERROR] {exc}", file=sys.stderr, flush=True)
        return 1
    finally:
        signal.signal(signal.SIGINT, prev_sigint)
        signal.signal(signal.SIGTERM, prev_sigterm)
        store.close()


if __name__ == "__main__":
    raise SystemExit(main())

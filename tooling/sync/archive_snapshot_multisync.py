#!/usr/bin/env python3
"""Continuous Archive Snapshot Sync loop runner & end-to-end validator for ethrex.

Mirrors the operational workflow of ``tooling/sync/docker_monitor.py`` (multisync),
adapted for bare-metal or containerized ``ethrex archive snapshot-sync`` nodes:

  1. Wipe the EL datadir cleanly (starting from zero). Only a directory that holds the marker
     file this script creates in an empty one is ever wiped.
  2. Restore the full archive from a snapshot ``manifest.json`` via
     ``ethrex archive snapshot-sync`` while recording RSS/CPU/disk telemetry.
  3. Boot the live archive node connected to an Engine API consensus client and
     wait until ``eth_syncing == false`` at or past the snapshot durable height.
  4. Soak live at the network tip for ``--tip-soak-seconds`` (default: 1800s / 30m),
     verifying continuous block progress and process/resource health.
  5. Run an end-to-end Archive Validation Gate (zero external Python dependencies):
       - Canonical block hash & stateRoot verification against the manifest
         (and optional external reference RPC).
       - Historical flat-state RPC matrix across genesis, fork activations,
         segment seams, durable snapshot cut, first live block, and tip. Every
         value is compared with the external reference RPC or, without one, with
         what ``eth_getProof`` proves at that block.
       - Independent pure-Python Keccak-256 + RLP + MPT cryptographic
         verification of EIP-1186 ``eth_getProof`` account & storage proofs
         plus ``keccak256(code) == codeHash``.
       - Negative temporal-isolation check (EIP-4788 beacon roots slot value
         at block B vs B+1) proving historical state does not bleed into tip.
       - Graceful ``SIGINT`` shutdown, ``ethrex archive stats`` coverage check,
         optional offline ``ethrex archive verify``, fast restart recovery, and
         post-restart historical + live proof verification.
     A check that is due and does not run fails the gate, as a wrong answer does.
  6. Persist logs, JSON summary, append-only ``run_history.log``, and optional
     Slack notifications. On failure, preserve the datadir for post-mortem
     inspection and exit non-zero; on success, loop cleanly (unless ``--once``).
"""

from __future__ import annotations

import argparse
import contextlib
import dataclasses
import fcntl
import functools
import io
import json
import os
import re
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import unittest
import unittest.mock
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Iterator, Optional

from publish_archive_snapshot import (
    MAX_MANIFEST_BYTES,
    MAX_RPC_BYTES,
    NEEDS_MAKE,
    RPC_VARIABLE,
    RedactingParser,
    make_with_reference_rpc,
    read_answer,
    redact,
    scrubbed_environ,
    serve_http,
    url_secrets,
)

# ---------------------------------------------------------------------------
# Pure-Python Keccak-256 (Ethereum original 0x01 padding, NOT NIST SHA3-256)
# ---------------------------------------------------------------------------

_KECCAK_RC = (
    0x0000000000000001, 0x0000000000008082, 0x800000000000808A, 0x8000000080008000,
    0x000000000000808B, 0x0000000080000001, 0x8000000080008081, 0x8000000000008009,
    0x000000000000008A, 0x0000000000000088, 0x0000000080008009, 0x000000008000000A,
    0x000000008000808B, 0x800000000000008B, 0x8000000000008089, 0x8000000000008003,
    0x8000000000008002, 0x8000000000000080, 0x000000000000800A, 0x800000008000000A,
    0x8000000080008081, 0x8000000000008080, 0x0000000080000001, 0x8000000080008008,
)
_KECCAK_ROT = (
    (0, 36, 3, 41, 18),
    (1, 44, 10, 45, 2),
    (62, 6, 43, 15, 61),
    (28, 55, 25, 21, 56),
    (27, 20, 39, 8, 14),
)
_MASK64 = (1 << 64) - 1


def _rol64(x: int, n: int) -> int:
    return ((x << n) | (x >> (64 - n))) & _MASK64


def _keccak_f1600(state: list[int]) -> list[int]:
    a = [[state[x + 5 * y] for y in range(5)] for x in range(5)]
    for rc in _KECCAK_RC:
        c = [a[x][0] ^ a[x][1] ^ a[x][2] ^ a[x][3] ^ a[x][4] for x in range(5)]
        d = [c[(x - 1) % 5] ^ _rol64(c[(x + 1) % 5], 1) for x in range(5)]
        for x in range(5):
            for y in range(5):
                a[x][y] ^= d[x]
        b = [[0] * 5 for _ in range(5)]
        for x in range(5):
            for y in range(5):
                b[y][(2 * x + 3 * y) % 5] = _rol64(a[x][y], _KECCAK_ROT[x][y])
        for x in range(5):
            for y in range(5):
                a[x][y] = b[x][y] ^ ((~b[(x + 1) % 5][y]) & b[(x + 2) % 5][y])
        a[0][0] ^= rc
    return [a[x][y] for y in range(5) for x in range(5)]


def keccak256(data: bytes) -> bytes:
    rate = 136
    padded = bytearray(data)
    padded.append(0x01)
    while len(padded) % rate != 0:
        padded.append(0x00)
    padded[-1] |= 0x80
    state = [0] * 25
    for off in range(0, len(padded), rate):
        for i in range(rate // 8):
            state[i] ^= int.from_bytes(padded[off + i * 8 : off + (i + 1) * 8], "little")
        state = _keccak_f1600(state)
    out = bytearray()
    for i in range(4):
        out.extend(state[i].to_bytes(8, "little"))
    return bytes(out)


# ---------------------------------------------------------------------------
# Pure-Python RLP & Merkle Patricia Trie (EIP-1186) Verifier
# ---------------------------------------------------------------------------

def rlp_encode(item: bytes | list[Any]) -> bytes:
    if isinstance(item, bytes):
        if len(item) == 1 and item[0] < 0x80:
            return item
        if len(item) <= 55:
            return bytes([0x80 + len(item)]) + item
        lb = len(item).to_bytes((len(item).bit_length() + 7) // 8, "big")
        return bytes([0xB7 + len(lb)]) + lb + item
    payload = b"".join(rlp_encode(x) for x in item)
    if len(payload) <= 55:
        return bytes([0xC0 + len(payload)]) + payload
    lb = len(payload).to_bytes((len(payload).bit_length() + 7) // 8, "big")
    return bytes([0xF7 + len(lb)]) + lb + payload


def rlp_decode(data: bytes) -> Any:
    val, end = _rlp_decode_at(data, 0)
    if end != len(data):
        raise ValueError(f"trailing RLP bytes: {end} != {len(data)}")
    return val


def _rlp_decode_at(data: bytes, pos: int) -> tuple[Any, int]:
    if pos >= len(data):
        raise ValueError("truncated RLP input")
    b = data[pos]
    if b < 0x80:
        return bytes([b]), pos + 1
    if b <= 0xB7:
        ln = b - 0x80
        end = pos + 1 + ln
        if end > len(data):
            raise ValueError("truncated RLP short string")
        return data[pos + 1 : end], end
    if b <= 0xBF:
        ll = b - 0xB7
        start = pos + 1 + ll
        if start > len(data):
            raise ValueError("truncated RLP long string length")
        ln = int.from_bytes(data[pos + 1 : start], "big")
        end = start + ln
        if end > len(data):
            raise ValueError("truncated RLP long string")
        return data[start:end], end
    if b <= 0xF7:
        ln = b - 0xC0
        end = pos + 1 + ln
        if end > len(data):
            raise ValueError("truncated RLP short list")
        return _rlp_decode_list(data, pos + 1, end), end
    ll = b - 0xF7
    start = pos + 1 + ll
    if start > len(data):
        raise ValueError("truncated RLP long list length")
    ln = int.from_bytes(data[pos + 1 : start], "big")
    end = start + ln
    if end > len(data):
        raise ValueError("truncated RLP long list")
    return _rlp_decode_list(data, start, end), end


def _rlp_decode_list(data: bytes, start: int, end: int) -> list[Any]:
    items = []
    pos = start
    while pos < end:
        item, pos = _rlp_decode_at(data, pos)
        items.append(item)
    if pos != end:
        raise ValueError("RLP list boundary mismatch")
    return items


def _to_nibbles(b: bytes) -> list[int]:
    out: list[int] = []
    for x in b:
        out.append(x >> 4)
        out.append(x & 0x0F)
    return out


def _unpack_compact(encoded: bytes) -> tuple[bool, list[int]]:
    if not encoded:
        raise ValueError("empty compact-encoded MPT path")
    nibs = _to_nibbles(encoded)
    flags = nibs[0]
    if flags > 3:
        raise ValueError(f"invalid compact prefix nibble: {flags}")
    is_leaf = bool(flags & 2)
    is_odd = bool(flags & 1)
    if not is_odd and len(nibs) < 2:
        raise ValueError("even compact path missing padding nibble")
    if not is_odd and nibs[1] != 0:
        raise ValueError("non-zero padding nibble in even compact path")
    return is_leaf, nibs[1:] if is_odd else nibs[2:]


EMPTY_TRIE_ROOT = keccak256(b"\x80")
EMPTY_CODE_HASH = keccak256(b"")


def _pack_compact(nibbles: list[int], is_leaf: bool) -> bytes:
    """Encode nibble path into Ethereum HP (hex-prefix) compact bytes."""
    odd = len(nibbles) & 1
    flag = (2 if is_leaf else 0) + odd
    out = bytearray()
    if odd:
        out.append((flag << 4) | nibbles[0])
        i = 1
    else:
        out.append(flag << 4)
        i = 0
    while i < len(nibbles):
        out.append((nibbles[i] << 4) | nibbles[i + 1])
        i += 2
    return bytes(out)


def _rlp_encode_int(n: int) -> bytes:
    if n == 0:
        return b""
    return n.to_bytes((n.bit_length() + 7) // 8, "big")


def _mpt_hash_node(entries: list[tuple[list[int], bytes]], depth: int) -> bytes:
    """Compute Ethereum MPT node encoding (raw RLP if < 32 bytes else keccak256)."""
    if not entries:
        return b""
    if len(entries) == 1:
        nibbles, val = entries[0]
        encoded = rlp_encode([_pack_compact(nibbles[depth:], True), val])
        return encoded if len(encoded) < 32 else keccak256(encoded)

    # Check common prefix across all entries at `depth`.
    first_nibs = entries[0][0]
    common = 0
    while depth + common < len(first_nibs):
        ch = first_nibs[depth + common]
        if all(depth + common < len(k) and k[depth + common] == ch for k, _ in entries[1:]):
            common += 1
        else:
            break
    if common > 0:
        child = _mpt_hash_node(entries, depth + common)
        ext = rlp_encode([_pack_compact(first_nibs[depth : depth + common], False), child])
        return ext if len(ext) < 32 else keccak256(ext)

    # Branch node (16 nibble slots + value slot).
    buckets: list[list[tuple[list[int], bytes]]] = [[] for _ in range(16)]
    branch_val = b""
    for nibs, val in entries:
        if len(nibs) == depth:
            branch_val = val
        else:
            buckets[nibs[depth]].append((nibs, val))
    node_items: list[bytes] = []
    for b in buckets:
        node_items.append(_mpt_hash_node(b, depth + 1) if b else b"")
    node_items.append(branch_val)
    encoded = rlp_encode(node_items)
    return encoded if len(encoded) < 32 else keccak256(encoded)


def compute_ordered_trie_root(values: list[bytes]) -> bytes:
    """Compute Ethereum ordered MPT root keyed by RLP(index) (transactionsRoot / receiptsRoot)."""
    if not values:
        return EMPTY_TRIE_ROOT
    entries: list[tuple[list[int], bytes]] = []
    for idx, val in enumerate(values):
        key_bytes = rlp_encode(_rlp_encode_int(idx))
        entries.append((_to_nibbles(key_bytes), val))
    entries.sort(key=lambda kv: kv[0])
    # Root node is ALWAYS hashed with keccak256 (even if encoded < 32 bytes).
    if len(entries) == 1:
        nibs, val = entries[0]
        return keccak256(rlp_encode([_pack_compact(nibs, True), val]))
    # Compute root encoding directly and hash it.
    first_nibs = entries[0][0]
    common = 0
    while common < len(first_nibs) and all(
        common < len(k) and k[common] == first_nibs[common] for k, _ in entries[1:]
    ):
        common += 1
    if common > 0:
        child = _mpt_hash_node(entries, common)
        return keccak256(rlp_encode([_pack_compact(first_nibs[:common], False), child]))
    buckets: list[list[tuple[list[int], bytes]]] = [[] for _ in range(16)]
    branch_val = b""
    for nibs, val in entries:
        if not nibs:
            branch_val = val
        else:
            buckets[nibs[0]].append((nibs, val))
    node_items = [_mpt_hash_node(b, 1) if b else b"" for b in buckets]
    node_items.append(branch_val)
    return keccak256(rlp_encode(node_items))


def compute_logs_bloom(logs: list[dict[str, Any]]) -> bytes:
    """Compute Ethereum 2048-bit (256-byte) logs bloom from RPC log dicts."""
    bloom = bytearray(256)

    def accrue(raw: bytes) -> None:
        h = keccak256(raw)
        for i in (0, 2, 4):
            bit = ((h[i] << 8) | h[i + 1]) & 0x7FF
            bloom[255 - (bit // 8)] |= 1 << (bit % 8)

    for log in logs:
        accrue(hex_to_bytes(log["address"]))
        for topic in log.get("topics", []):
            accrue(hex_to_bytes(topic))
    return bytes(bloom)


def encode_rpc_receipt_consensus(rcpt: dict[str, Any]) -> bytes:
    """Encode an Ethereum JSON-RPC receipt object into its exact consensus trie payload."""
    tx_type = hex_to_int(rcpt.get("type", "0x0"))
    if rcpt.get("root") is not None:
        outcome = hex_to_bytes(rcpt["root"])
    else:
        status = hex_to_int(rcpt.get("status", "0x0"))
        outcome = _rlp_encode_int(status)
    cum_gas = _rlp_encode_int(hex_to_int(rcpt["cumulativeGasUsed"]))
    bloom = hex_to_bytes(rcpt["logsBloom"])
    encoded_logs: list[Any] = []
    for log in rcpt.get("logs", []):
        addr = hex_to_bytes(log["address"])
        topics = [hex_to_bytes(t) for t in log.get("topics", [])]
        data = hex_to_bytes(log.get("data", "0x"))
        encoded_logs.append([addr, topics, data])
    payload = rlp_encode([outcome, cum_gas, bloom, encoded_logs])
    if tx_type == 0:
        return payload
    return bytes([tx_type]) + payload


def verify_mpt_proof(root: bytes, key_hash: bytes, proof_hex: list[str]) -> Optional[bytes]:
    """Cryptographically verify an EIP-1186 MPT inclusion or exclusion proof.

    Returns the RLP-encoded leaf payload for inclusion, or ``None`` for a valid
    exclusion proof. Raises ``ValueError`` if the proof is malformed or fails
    cryptographic verification against ``root``.
    """
    if len(root) != 32:
        raise ValueError(f"expected 32-byte trie root, got {len(root)}")
    if root == EMPTY_TRIE_ROOT:
        if proof_hex:
            raise ValueError("non-empty proof supplied for empty trie root")
        return None

    nodes_by_hash: dict[bytes, Any] = {}
    for h in proof_hex:
        raw_node = hex_to_bytes(h)
        nodes_by_hash[keccak256(raw_node)] = rlp_decode(raw_node)

    key_nibs = _to_nibbles(key_hash)
    cur_ref: Any = root
    idx = 0
    steps = 0
    while True:
        steps += 1
        if steps > 128:
            raise ValueError("MPT proof depth limit exceeded")
        if isinstance(cur_ref, list):
            node = cur_ref
        else:
            if cur_ref == b"":
                return None
            if len(cur_ref) != 32:
                raise ValueError(f"unexpected embedded node ref len {len(cur_ref)}")
            if cur_ref not in nodes_by_hash:
                raise ValueError(f"missing MPT proof node {cur_ref.hex()}")
            node = nodes_by_hash[cur_ref]

        if len(node) == 17:
            if idx == len(key_nibs):
                return node[16] or None
            cur_ref = node[key_nibs[idx]]
            idx += 1
        elif len(node) == 2:
            is_leaf, path = _unpack_compact(node[0])
            if key_nibs[idx : idx + len(path)] != path:
                return None
            idx += len(path)
            if is_leaf:
                if idx != len(key_nibs):
                    raise ValueError(f"leaf path length mismatch: {idx} != {len(key_nibs)}")
                return node[1]
            cur_ref = node[1]
        else:
            raise ValueError(f"invalid MPT node arity {len(node)}")


# ---------------------------------------------------------------------------
# Helpers: hex, formatting, HTTP/JSON-RPC, telemetry, Slack
# ---------------------------------------------------------------------------

def hex_to_bytes(h: str) -> bytes:
    s = h[2:] if h.startswith(("0x", "0X")) else h
    if len(s) % 2:
        s = "0" + s
    return bytes.fromhex(s)


def hex_to_int(h: str) -> int:
    return int(h, 16)


def parse_quantity(value: Any) -> int:
    """The integer in an RPC answer that has to be one: hex digits after ``0x``."""
    if not isinstance(value, str) or not re.fullmatch(r"0x[0-9a-fA-F]+", value):
        raise ValueError(f"expected a hex quantity, got {value!r}")
    return int(value, 16)


def parse_data(value: Any) -> bytes:
    """The bytes in an RPC answer that has to hold some, or none as ``0x``."""
    if not isinstance(value, str) or not re.fullmatch(r"0x([0-9a-fA-F]{2})*", value):
        raise ValueError(f"expected hex data, got {str(value)[:80]!r}")
    return bytes.fromhex(value[2:])


def word32_hex(v: int) -> str:
    return "0x" + v.to_bytes(32, "big").hex()


def fmt_duration(seconds: float) -> str:
    secs = max(0, int(round(seconds)))
    h, rem = divmod(secs, 3600)
    m, s = divmod(rem, 60)
    if h:
        return f"{h}h {m:02d}m {s:02d}s"
    if m:
        return f"{m}m {s:02d}s"
    return f"{s}s"


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def http_get_json(url: str, timeout: int = 30) -> dict[str, Any]:
    """The JSON at ``url``, up to the size a client takes. Redirects count as failures."""
    req = urllib.request.Request(url, headers={"User-Agent": "ethrex-archive-multisync/1.0"})
    return json.loads(read_answer(req, MAX_MANIFEST_BYTES, timeout).decode("utf-8"))


class RpcError(RuntimeError):
    """The error that an RPC server answered with."""

    def __init__(self, call: str, error: Any) -> None:
        super().__init__(f"RPC {call} error: {error}")
        self.code = error.get("code") if isinstance(error, dict) else None


def rpc_call(url: str, method: str, params: Optional[list[Any]] = None, timeout: int = 120) -> Any:
    payload = json.dumps(
        {"jsonrpc": "2.0", "id": 1, "method": method, "params": params or []}
    ).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=payload,
        headers={
            "Content-Type": "application/json",
            "User-Agent": "ethrex-archive-multisync/1.0",
        },
    )
    body = json.loads(read_answer(req, MAX_RPC_BYTES, timeout).decode("utf-8"))
    if "error" in body and body["error"] is not None:
        raise RpcError(f"{method}({params})", body["error"])
    return body.get("result")


def try_rpc_call(url: str, method: str, params: Optional[list[Any]] = None, timeout: int = 10) -> tuple[bool, Any]:
    try:
        return True, rpc_call(url, method, params, timeout=timeout)
    except Exception as exc:
        return False, exc


def fetch_header_via_rpc(url: str, block_num: int, timeout: int = 30) -> dict[str, Any]:
    """Fetch a canonical block header even on EIP-4444 / history-off nodes.

    Tries ``eth_getHeaderByNumber`` first (supported when bodies are omitted) and
    falls back to ``eth_getBlockByNumber(..., false)``.
    """
    bhex = hex(block_num)
    ok, res = try_rpc_call(url, "eth_getHeaderByNumber", [bhex], timeout=timeout)
    if ok and isinstance(res, dict) and res.get("stateRoot"):
        return res
    res = rpc_call(url, "eth_getBlockByNumber", [bhex, False], timeout=timeout)
    if not isinstance(res, dict) or not res.get("stateRoot"):
        raise RuntimeError(f"missing header for block {block_num}")
    return res


def sample_process_stats(pid: int) -> dict[str, Any]:
    """Sample RSS (MiB) and cumulative CPU seconds for ``pid`` (Linux/macOS safe)."""
    stats: dict[str, Any] = {"pid": pid, "rss_mib": None, "cpu_sec": None}
    proc_status = Path(f"/proc/{pid}/status")
    if proc_status.exists():
        try:
            for line in proc_status.read_text().splitlines():
                if line.startswith("VmRSS:"):
                    kb = int(line.split()[1])
                    stats["rss_mib"] = round(kb / 1024.0, 2)
                    break
        except Exception:
            pass
    proc_stat = Path(f"/proc/{pid}/stat")
    if proc_stat.exists():
        try:
            txt = proc_stat.read_text()
            rest = txt[txt.rfind(")") + 2 :].split()
            utime, stime = int(rest[11]), int(rest[12])
            hz = os.sysconf(os.sysconf_names["SC_CLK_TCK"])
            stats["cpu_sec"] = round((utime + stime) / float(hz), 2)
        except Exception:
            pass
    if stats["rss_mib"] is None:
        try:
            out = subprocess.check_output(
                ["ps", "-o", "rss=", "-p", str(pid)], stderr=subprocess.DEVNULL
            ).decode().strip()
            if out:
                stats["rss_mib"] = round(int(out) / 1024.0, 2)
        except Exception:
            pass
    return stats


def dir_size_bytes(path: Path) -> int:
    if not path.exists():
        return 0
    try:
        out = subprocess.check_output(["du", "-sb", str(path)], stderr=subprocess.DEVNULL).decode()
        return int(out.split()[0])
    except Exception:
        total = 0
        for root, _, files in os.walk(path):
            for fname in files:
                try:
                    total += os.path.getsize(os.path.join(root, fname))
                except OSError:
                    pass
        return total


def free_disk_gib(path: Path) -> float:
    probe = path
    while not probe.exists() and probe.parent != probe:
        probe = probe.parent
    usage = shutil.disk_usage(probe)
    return usage.free / (1024.0 ** 3)


def send_slack(webhook_url: Optional[str], title: str, fields: list[tuple[str, str]]) -> None:
    if not webhook_url:
        return
    body = "\n".join(f"*{k}:* {v}" for k, v in fields)
    payload = json.dumps(
        {
            "blocks": [
                {"type": "header", "text": {"type": "plain_text", "text": title[:150]}},
                {"type": "section", "text": {"type": "mrkdwn", "text": body}},
            ]
        }
    ).encode("utf-8")
    req = urllib.request.Request(
        webhook_url, data=payload, headers={"Content-Type": "application/json"}
    )
    try:
        with urllib.request.urlopen(req, timeout=10):
            pass
    except Exception:
        pass


# ---------------------------------------------------------------------------
# Canonical Network Validation Fixtures
# ---------------------------------------------------------------------------

MAINNET_BEACON_ROOTS = "0x000f3df6d732807ef1319fb7b8bb8522d0beac02"
MAINNET_DEPOSIT = "0x00000000219ab540356cbb839cbe05303d7705fa"
MAINNET_VITALIK = "0xd8da6bf26964af9d7eed9e03e53415d37aa96045"
MAINNET_EF = "0xde0b295669a9fd93d5f28d9ec85e40f4cb697bae"
MAINNET_WETH9 = "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"
MAINNET_ABSENT = "0x000000000000000000000000000000000000dead"

NETWORK_CANCUN_BLOCK = {
    "mainnet": 19_426_587,
    "sepolia": 5_187_023,
    "hoodi": 0,
}


def canonical_accounts_for_network(network: str) -> list[dict[str, Any]]:
    net = network.lower()
    if net == "mainnet":
        return [
            {"label": "vitalik", "address": MAINNET_VITALIK, "storage_slots": [], "min_code_block": None},
            {"label": "ef", "address": MAINNET_EF, "storage_slots": [], "min_code_block": 1_150_000},
            {"label": "deposit", "address": MAINNET_DEPOSIT, "storage_slots": [0], "min_code_block": 11_184_524},
            {"label": "beacon_roots", "address": MAINNET_BEACON_ROOTS, "storage_slots": [], "min_code_block": 19_426_587},
            {"label": "weth9", "address": MAINNET_WETH9, "storage_slots": [], "min_code_block": 4_719_568, "skip_storage_proof": True},
        ]
    # Generic EIP-4788 & zero/burn addresses work on Sepolia/Hoodi too
    return [
        {"label": "beacon_roots", "address": MAINNET_BEACON_ROOTS, "storage_slots": [], "min_code_block": NETWORK_CANCUN_BLOCK.get(net, 0)},
        {"label": "zero", "address": "0x0000000000000000000000000000000000000000", "storage_slots": [], "min_code_block": None},
    ]


def build_validation_heights(
    manifest: dict[str, Any],
    durable_block: int,
    live_tip: int,
    stride: int,
    from_block: int = 0,
    max_proof_heights: int = 16,
) -> tuple[list[int], list[int]]:
    """Derive deterministic flat-state and EIP-1186 proof heights covering every
    fork, segment seam, durable snapshot cut, first live block, and tip."""
    flat_set: set[int] = set()
    proof_set: set[int] = set()

    def add_both(b: int) -> None:
        if from_block <= b <= live_tip:
            flat_set.add(b)
            proof_set.add(b)

    def add_flat(b: int) -> None:
        if from_block <= b <= live_tip:
            flat_set.add(b)

    # 1. Start (genesis or --from-block), durable cut, first live block, live tip
    add_both(from_block)
    add_both(durable_block)
    if durable_block + 1 <= live_tip:
        add_both(durable_block + 1)
    add_both(live_tip)
    if stride > 0:
        aligned_durable = (durable_block // stride) * stride
        add_both(aligned_durable)

    # 2. Segment boundaries & seam windows
    for seg in manifest.get("archive_segments", []):
        sf = int(seg["from_block"])
        st = int(seg["to_block"])
        if st < from_block:
            continue
        add_both(max(sf, from_block))
        add_both(st)
        for delta in (-stride, -1, 1, stride):
            add_flat(st + delta)

    # 3. Canonical fork activations (deduplicated by block number)
    fork_blocks = sorted({int(v) for v in manifest.get("forks", {}).values() if from_block <= int(v) <= live_tip})
    for fb in fork_blocks:
        add_flat(fb)
        if stride > 0:
            aligned = (fb // stride) * stride
            if from_block <= aligned <= live_tip:
                proof_set.add(aligned)
        else:
            proof_set.add(fb)

    flat_heights = sorted(flat_set)
    # Keep proof heights bounded while always retaining start, seams, durable, durable+1, tip
    pinned = {
        b
        for b in [from_block, durable_block, durable_block + 1, live_tip]
        + [int(s["to_block"]) for s in manifest.get("archive_segments", [])]
        if from_block <= b <= live_tip
    }
    proof_list = sorted(proof_set)
    if len(proof_list) > max_proof_heights:
        extras = [b for b in proof_list if b not in pinned]
        budget = max(0, max_proof_heights - len(pinned))
        if budget > 0 and extras:
            step = max(1, len(extras) // budget)
            chosen = extras[::step][:budget]
        else:
            chosen = []
        proof_list = sorted(pinned | set(chosen))

    return flat_heights, proof_list


# ---------------------------------------------------------------------------
# End-to-End Archive Validation Gate
# ---------------------------------------------------------------------------

@dataclass
class ValidationReport:
    passed: bool = False
    anchor_checks: int = 0
    flat_state_checks: int = 0
    proof_checks: int = 0
    history_checks: int = 0
    reference_matches: int = 0
    # None when it was not checked, and then the next field says why.
    temporal_isolation_passed: Optional[bool] = None
    temporal_isolation_skipped: str = ""
    restart_recovery_sec: Optional[float] = None
    post_restart_checks: int = 0
    archive_stats_summary: str = ""
    failures: list[str] = field(default_factory=list)
    timings_sec: dict[str, float] = field(default_factory=dict)


def isolation_outcome(validation: dict[str, Any]) -> str:
    """What a :class:`ValidationReport`, as a dictionary, says of temporal isolation."""
    if validation.get("temporal_isolation_passed") is None:
        return f"skipped ({validation.get('temporal_isolation_skipped') or 'not reached'})"
    return "passed" if validation["temporal_isolation_passed"] else "FAILED"


def history_requested(history_profile: Optional[str]) -> bool:
    return (history_profile or "").strip().lower() not in ("", "none", "off")


def resolve_expected_history_segments(
    manifest: dict[str, Any],
    durable_block: int,
    history_profile: str,
) -> list[dict[str, Any]]:
    """Mirror Rust `resolve_history_plan`: filter `chain_history_segments` to the
    contiguous tail covering the requested `history_profile`."""
    segs = sorted(
        manifest.get("chain_history_segments", []),
        key=lambda s: (int(s["from_block"]), int(s["to_block"])),
    )
    prof = history_profile.strip().lower()
    if not segs or not history_requested(history_profile):
        return []
    if prof == "all":
        floor = 0
    elif prof in ("cl-window", "cl_window", "default"):
        floor = max(0, durable_block - (33024 * 32 + 7200))
    elif prof.endswith("epochs") and prof[:-6].isdigit():
        floor = max(0, durable_block - (int(prof[:-6]) * 32 + 7200))
    elif prof.startswith("from-fork:"):
        fork_name = prof.split(":", 1)[1].strip()
        forks = {k.lower(): int(v) for k, v in manifest.get("forks", {}).items()}
        if fork_name not in forks:
            raise RuntimeError(f"unknown history fork {fork_name!r} in manifest")
        floor = forks[fork_name]
    else:
        floor = 0
    return [s for s in segs if int(s["to_block"]) >= floor and int(s["from_block"]) <= durable_block]


def log_payload(log: dict[str, Any]) -> tuple[str, list[str], str]:
    return log["address"].lower(), [topic.lower() for topic in log["topics"]], log["data"].lower()


def check_history_capability(caps: Any, name: str, expected_oldest: Optional[int]) -> None:
    """Raise unless ``eth_capabilities`` says that `name` is served, from `expected_oldest` on."""
    entry = caps.get(name) if isinstance(caps, dict) else None
    if not isinstance(entry, dict):
        raise ValueError("it is missing")
    if entry.get("disabled") is not False:
        raise ValueError(f"disabled={entry.get('disabled')!r} when history was requested")
    oldest = parse_quantity(entry.get("oldestBlock"))
    if expected_oldest is not None and oldest != expected_oldest:
        raise ValueError(f"oldestBlock={oldest} != expected {expected_oldest}")


# Where the header of a block, as a list, has what `eth_getBlockByNumber` calls by these names.
HEADER_FIELDS = {
    "parentHash": 0,
    "stateRoot": 3,
    "transactionsRoot": 4,
    "receiptsRoot": 5,
    "logsBloom": 6,
}


def manifest_block_hashes(segments: list[dict[str, Any]]) -> dict[int, bytes]:
    """The block hashes that the manifest gives for its chain-history `segments`: of the first and
    the last block of each, and of the one before it."""
    hashes: dict[int, bytes] = {}
    for segment in segments:
        first, last = int(segment["from_block"]), int(segment["to_block"])
        for block, name in ((first - 1, "parent_hash"), (first, "first_hash"), (last, "block_hash")):
            found = parse_data(segment[name])
            if block >= 0 and hashes.setdefault(block, found) != found:
                raise ValueError(f"the manifest has two hashes for block {block}")
    return hashes


def check_block_transactions(raw_block: bytes, block: dict[str, Any]) -> list[Any]:
    """The header of the RLP-encoded `raw_block`. Raise unless its hash is the one of `block`, it
    has the fields that `block` shows, and it commits to the transactions of both."""
    header, txs = rlp_decode(raw_block)[:2]
    if keccak256(rlp_encode(header)) != parse_data(block["hash"]):
        raise ValueError(f"the raw block is not block {block['hash']}")
    for name, index in HEADER_FIELDS.items():
        if header[index] != parse_data(block[name]):
            raise ValueError(f"{name} {block[name]} != raw header 0x{header[index].hex()}")
    # A legacy transaction is a list, any other one a string that holds its envelope.
    payloads = [tx if isinstance(tx, bytes) else rlp_encode(tx) for tx in txs]
    root = compute_ordered_trie_root(payloads)
    if root != header[4]:
        raise ValueError(
            f"reconstructed transactionsRoot 0x{root.hex()} != header {block['transactionsRoot']}"
        )
    if len(payloads) != len(block["transactions"]):
        raise ValueError(f"{len(payloads)} raw transactions != {len(block['transactions'])}")
    for index, (payload, tx) in enumerate(zip(payloads, block["transactions"])):
        if keccak256(payload) != parse_data(tx["hash"]):
            raise ValueError(f"transaction {index} is 0x{keccak256(payload).hex()}, not {tx['hash']}")
    return header


def verify_chain_history_heights(
    rpc_url: str,
    heights: list[int],
    timeout: int,
    expected_oldest: Optional[int] = None,
    oldest_state: int = 0,
    expected_hashes: Optional[dict[int, bytes]] = None,
) -> tuple[int, list[str]]:
    """Independently verify transactionsRoot, receiptsRoot, and logs blooms, tx lookups,
    eth_getLogs parity, debug_traceBlockByNumber of one block, eth_capabilities, and EIP-4444
    boundary refusal (`4444`) below `expected_oldest`. Ommers and withdrawals are not checked.
    The block traced is one after `oldest_state`, since it runs on the state before it.
    Everything is checked against the raw header of the block, whose hash has to be the one in
    `expected_hashes`, if it is there: a block of another chain would agree with itself."""
    checks = 0
    failures: list[str] = []
    traceable: list[tuple[int, int]] = []

    # Verify eth_capabilities reports active history matching expected_oldest.
    try:
        caps = rpc_call(rpc_url, "eth_capabilities", [], timeout=timeout)
    except Exception as exc:
        caps = None
        failures.append(f"eth_capabilities failed: {exc}")
    for field_name in ("blocks", "receipts", "logs", "tx"):
        try:
            check_history_capability(caps, field_name, expected_oldest)
            checks += 1
        except ValueError as exc:
            failures.append(f"eth_capabilities.{field_name}: {exc}")

    # Verify EIP-4444 fail-closed refusal (`4444`) strictly below `expected_oldest` (when > 1).
    if expected_oldest is not None and expected_oldest > 1:
        pruned_blk = expected_oldest - 1
        phex = hex(pruned_blk)
        for method, params in (
            ("eth_getBlockByNumber", [phex, True]),
            ("eth_getBlockReceipts", [phex]),
            ("eth_getLogs", [{"fromBlock": phex, "toBlock": phex}]),
        ):
            try:
                rpc_call(rpc_url, method, params, timeout=timeout)
                failures.append(
                    f"EIP-4444 boundary violation: {method}({pruned_blk}) succeeded below oldestBlock={expected_oldest}"
                )
            except Exception as exc:
                code = exc.code if isinstance(exc, RpcError) else None
                if type(code) is int and code == 4444:
                    checks += 1
                else:
                    failures.append(
                        f"EIP-4444 boundary error mismatch for {method}({pruned_blk}): {exc}"
                    )

    # Where every segment starts and ends, wherever the blocks below are sampled from.
    expected_hashes = expected_hashes or {}
    for blk, expected in sorted(expected_hashes.items()):
        if blk < (expected_oldest or 0):
            continue
        try:
            raw_header = parse_data(rpc_call(rpc_url, "debug_getRawHeader", [hex(blk)], timeout=timeout))
            if keccak256(raw_header) != expected:
                raise ValueError(f"0x{keccak256(raw_header).hex()} != manifest 0x{expected.hex()}")
            checks += 1
        except Exception as exc:
            failures.append(f"history header {blk}: {exc}")

    for blk in heights:
        bhex = hex(blk)
        try:
            block = rpc_call(rpc_url, "eth_getBlockByNumber", [bhex, True], timeout=timeout)
            if not block:
                failures.append(f"history block {blk}: eth_getBlockByNumber returned null")
                continue
            txs = block["transactions"]
            raw_block = rpc_call(rpc_url, "debug_getRawBlock", [bhex], timeout=timeout)
            try:
                header = check_block_transactions(parse_data(raw_block), block)
                expected = expected_hashes.get(blk)
                if expected is not None and parse_data(block["hash"]) != expected:
                    raise ValueError(f"{block['hash']} != manifest 0x{expected.hex()}")
                checks += 1
            except ValueError as exc:
                # Nothing else in the answers can be told right from wrong without its header.
                failures.append(f"history block {blk}: {exc}")
                continue
            receipts = rpc_call(rpc_url, "eth_getBlockReceipts", [bhex], timeout=timeout)
            if receipts is None or len(receipts) != len(txs):
                failures.append(
                    f"history block {blk}: receipts len {None if receipts is None else len(receipts)} != txs len {len(txs)}"
                )
                continue

            # Reconstruct consensus receiptsRoot and aggregate 2048-bit logsBloom independently.
            encoded_rcpts = [encode_rpc_receipt_consensus(r) for r in receipts]
            got_rcpt_root = compute_ordered_trie_root(encoded_rcpts)
            if got_rcpt_root != header[5]:
                failures.append(
                    f"history block {blk}: reconstructed receiptsRoot 0x{got_rcpt_root.hex()} != header 0x{header[5].hex()}"
                )
            all_logs = [log for r in receipts for log in r.get("logs", [])]
            got_bloom = compute_logs_bloom(all_logs)
            if got_bloom != header[6]:
                failures.append(f"history block {blk}: reconstructed logsBloom != header logsBloom")
            checks += 2

            # Verify eth_getTransactionByHash & eth_getTransactionReceipt on first and last tx.
            sample_indices = sorted({0, len(txs) - 1}) if txs else []
            for idx in sample_indices:
                tx_obj = txs[idx]
                tx_hash = tx_obj["hash"]
                got_tx = rpc_call(rpc_url, "eth_getTransactionByHash", [tx_hash], timeout=timeout)
                if not got_tx or got_tx.get("blockHash", "").lower() != block["hash"].lower() or hex_to_int(got_tx["transactionIndex"]) != idx:
                    failures.append(f"history block {blk} tx {tx_hash}: eth_getTransactionByHash mismatch")
                got_rcpt = rpc_call(rpc_url, "eth_getTransactionReceipt", [tx_hash], timeout=timeout)
                if not got_rcpt or got_rcpt.get("blockHash", "").lower() != block["hash"].lower() or hex_to_int(got_rcpt["transactionIndex"]) != idx:
                    failures.append(f"history block {blk} tx {tx_hash}: eth_getTransactionReceipt mismatch")
                checks += 2

            # Verify eth_getLogs matches decoded receipts exactly for this block.
            got_logs = rpc_call(
                rpc_url,
                "eth_getLogs",
                [{"fromBlock": bhex, "toBlock": bhex}],
                timeout=timeout,
            )
            if len(got_logs) != len(all_logs):
                failures.append(
                    f"history block {blk}: eth_getLogs returned {len(got_logs)} logs != {len(all_logs)} in receipts"
                )
            else:
                for li, (gl, el) in enumerate(zip(got_logs, all_logs)):
                    if log_payload(gl) != log_payload(el):
                        failures.append(f"history block {blk} log[{li}]: eth_getLogs payload mismatch")
                        break
            checks += 1

            if txs and blk > oldest_state:
                traceable.append((len(txs), blk))
        except Exception as exc:
            failures.append(f"history validation block {blk}: {exc}")

    # Verify debug_traceBlockByNumber on the smallest non-empty block (proves state + body join!).
    if traceable:
        count, blk = min(traceable)
        try:
            traces = rpc_call(
                rpc_url,
                "debug_traceBlockByNumber",
                [hex(blk), {"tracer": "callTracer"}],
                timeout=timeout,
            )
            if not isinstance(traces, list) or len(traces) != count:
                raise ValueError(f"returned {type(traces).__name__} len != {count}")
            checks += 1
        except Exception as exc:
            failures.append(f"history block {blk}: debug_traceBlockByNumber: {exc}")
    else:
        failures.append(
            f"no block was traced: none of {heights} after {oldest_state} is known to have transactions"
        )

    return checks, failures


@dataclass(frozen=True)
class AccountState:
    """What an account holds at a block, with the values of the storage slots asked for."""

    balance: int
    nonce: int
    code_hash: bytes
    storage: tuple[int, ...]


# The same few contracts are read at every block.
hash_of_code = functools.lru_cache(maxsize=64)(keccak256)


def read_account(
    url: str, block_num: int, address: str, storage_slots: list[int], timeout: int
) -> AccountState:
    """The account as the flat-state methods return it."""

    def read(method: str, *params: str) -> Any:
        return rpc_call(url, method, [address, *params, hex(block_num)], timeout=timeout)

    return AccountState(
        balance=parse_quantity(read("eth_getBalance")),
        nonce=parse_quantity(read("eth_getTransactionCount")),
        code_hash=hash_of_code(parse_data(read("eth_getCode"))),
        storage=tuple(
            parse_quantity(read("eth_getStorageAt", word32_hex(slot))) for slot in storage_slots
        ),
    )


def prove_account(
    rpc_url: str,
    block_num: int,
    header: dict[str, Any],
    address: str,
    storage_slots: list[int],
    timeout: int,
) -> AccountState:
    """The account as ``eth_getProof`` proves it against ``header['stateRoot']``."""
    where = f"block {block_num} {address}"
    slot_hexes = [word32_hex(s) for s in storage_slots]
    proof = rpc_call(rpc_url, "eth_getProof", [address, slot_hexes, hex(block_num)], timeout=timeout)

    state_root = hex_to_bytes(header["stateRoot"])
    acct_rlp = verify_mpt_proof(state_root, keccak256(hex_to_bytes(address)), proof["accountProof"])
    proof_code_hash = parse_data(proof["codeHash"])
    if acct_rlp is None:
        # Cryptographically proven account absence
        balance, nonce, storage_root, code_hash = 0, 0, EMPTY_TRIE_ROOT, EMPTY_CODE_HASH
        if proof_code_hash == b"\x00" * 32:
            proof_code_hash = EMPTY_CODE_HASH
    else:
        decoded = rlp_decode(acct_rlp)
        if not isinstance(decoded, list) or len(decoded) != 4:
            raise ValueError(f"{where}: invalid RLP account tuple")
        nonce, balance = (int.from_bytes(field, "big") for field in decoded[:2])
        storage_root, code_hash = decoded[2:]
        if storage_root != parse_data(proof["storageHash"]):
            raise ValueError(f"{where}: MPT storageRoot != proof storageHash")
    if (balance, nonce) != (parse_quantity(proof["balance"]), parse_quantity(proof["nonce"])):
        raise ValueError(f"{where}: MPT balance or nonce != those of the proof")
    if code_hash != proof_code_hash:
        raise ValueError(f"{where}: MPT codeHash != proof codeHash")

    storage = []
    for idx, slot in enumerate(storage_slots):
        sp = proof["storageProof"][idx]
        if parse_quantity(sp["key"]) != slot:
            raise ValueError(f"{where}: storageProof key mismatch")
        val_rlp = verify_mpt_proof(storage_root, keccak256(slot.to_bytes(32, "big")), sp["proof"])
        value = 0 if val_rlp is None else int.from_bytes(rlp_decode(val_rlp), "big")
        if value != parse_quantity(sp["value"]):
            raise ValueError(f"{where} slot {slot}: proven={value} proof_val={sp['value']}")
        storage.append(value)
    return AccountState(balance, nonce, code_hash, tuple(storage))


def check_same_account(got: AccountState, expected: AccountState, source: str) -> None:
    """Raise unless both are the same, naming what differs from what `source` has."""
    differ = [
        f"{name}: {getattr(got, name)!r} != {getattr(expected, name)!r}"
        for name in ("balance", "nonce", "code_hash", "storage")
        if getattr(got, name) != getattr(expected, name)
    ]
    if differ:
        raise ValueError(f"mismatch vs {source}: {'; '.join(differ)}")


def verify_account_and_storage_proof(
    rpc_url: str,
    block_num: int,
    header: dict[str, Any],
    address: str,
    storage_slots: list[int],
    timeout: int = 120,
    reference_rpc: Optional[str] = None,
) -> tuple[int, int]:
    """Verify the ``eth_getProof`` of an account, its storage slots and its code against
    ``header['stateRoot']``, and that the flat-state methods, and those of `reference_rpc`, return
    what it proves. Returns ``(proof_checks, ref_matches)``."""
    proven = prove_account(rpc_url, block_num, header, address, storage_slots, timeout)
    flat = read_account(rpc_url, block_num, address, storage_slots, timeout)
    check_same_account(flat, proven, "the proof")
    if reference_rpc:
        reference = read_account(reference_rpc, block_num, address, storage_slots, timeout)
        check_same_account(proven, reference, "reference RPC")
    return 1 + len(storage_slots), int(bool(reference_rpc))


def run_live_validation_gate(
    rpc_url: str,
    network: str,
    manifest: dict[str, Any],
    durable_block: int,
    live_tip: int,
    stride: int,
    from_block: int = 0,
    reference_rpc: Optional[str] = None,
    rpc_timeout: int = 120,
    max_proof_heights: int = 16,
    history_profile: str = "none",
) -> ValidationReport:
    """Execute the full live archive validation gate against ``rpc_url``."""
    rep = ValidationReport()
    t_total = time.monotonic()

    # 1. Anchor & canonical header verification against manifest
    t0 = time.monotonic()
    durable_entry = max(
        manifest.get("state_snapshots", []),
        key=lambda e: int(e.get("to_block", 0)),
        default=None,
    )
    if durable_entry is not None and int(durable_entry["to_block"]) == durable_block:
        hdr_d = fetch_header_via_rpc(rpc_url, durable_block, timeout=rpc_timeout)
        if hdr_d["hash"].lower() != durable_entry["block_hash"].lower():
            rep.failures.append(
                f"durable block {durable_block} hash mismatch: {hdr_d['hash']} != {durable_entry['block_hash']}"
            )
        if hdr_d["stateRoot"].lower() != durable_entry["state_root"].lower():
            rep.failures.append(
                f"durable block {durable_block} stateRoot mismatch: {hdr_d['stateRoot']} != {durable_entry['state_root']}"
            )
        rep.anchor_checks += 1

    for seg in manifest.get("archive_segments", []):
        sb = int(seg["to_block"])
        if from_block <= sb <= live_tip:
            hdr_s = fetch_header_via_rpc(rpc_url, sb, timeout=rpc_timeout)
            if hdr_s["hash"].lower() != seg["block_hash"].lower():
                rep.failures.append(
                    f"segment boundary {sb} hash mismatch: {hdr_s['hash']} != {seg['block_hash']}"
                )
            if hdr_s["stateRoot"].lower() != seg["state_root"].lower():
                rep.failures.append(
                    f"segment boundary {sb} stateRoot mismatch: {hdr_s['stateRoot']} != {seg['state_root']}"
                )
            rep.anchor_checks += 1

    if reference_rpc:
        for b in sorted({from_block, durable_block, live_tip}):
            h_loc = fetch_header_via_rpc(rpc_url, b, timeout=rpc_timeout)
            try:
                h_ref = fetch_header_via_rpc(reference_rpc, b, timeout=rpc_timeout)
            except Exception as exc:
                rep.failures.append(f"reference RPC header {b}: {exc}")
                continue
            if h_loc["hash"].lower() != h_ref["hash"].lower() or h_loc["stateRoot"].lower() != h_ref["stateRoot"].lower():
                rep.failures.append(f"block {b} header mismatch vs reference RPC")
            else:
                rep.reference_matches += 1
    rep.timings_sec["anchors"] = round(time.monotonic() - t0, 3)

    flat_heights, proof_heights = build_validation_heights(
        manifest=manifest,
        durable_block=durable_block,
        live_tip=live_tip,
        stride=stride,
        from_block=from_block,
        max_proof_heights=max_proof_heights,
    )
    accounts = canonical_accounts_for_network(network)
    cancun_block = NETWORK_CANCUN_BLOCK.get(
        network.lower(), int(manifest.get("forks", {}).get("cancun", 0))
    )
    # The first block that writes to the EIP-4788 contract: the genesis block calls none.
    first_beacon_root = max(cancun_block, 1)

    def beacon_root_slot(header: dict[str, Any]) -> int:
        return parse_quantity(header["timestamp"]) % 8191 + 8191

    # 2. Historical flat-state matrix across all selected heights
    t1 = time.monotonic()
    for blk in flat_heights:
        bhex = hex(blk)
        try:
            hdr = fetch_header_via_rpc(rpc_url, blk, timeout=rpc_timeout)
        except Exception as exc:
            rep.failures.append(f"flat header {blk}: {exc}")
            continue
        for acct in accounts:
            addr, slots = acct["address"], acct["storage_slots"]
            try:
                flat = read_account(rpc_url, blk, addr, slots, rpc_timeout)
                if reference_rpc:
                    expected_state = read_account(reference_rpc, blk, addr, slots, rpc_timeout)
                    check_same_account(flat, expected_state, "reference RPC")
                    rep.reference_matches += 1
                else:
                    expected_state = prove_account(rpc_url, blk, hdr, addr, slots, rpc_timeout)
                    check_same_account(flat, expected_state, "the proof")
                min_code_blk = acct.get("min_code_block")
                if min_code_blk is not None and blk >= min_code_blk and flat.code_hash == EMPTY_CODE_HASH:
                    raise ValueError("expected non-empty contract code")
                rep.flat_state_checks += 3 + len(slots)
            except Exception as exc:
                rep.failures.append(f"flat state block {blk} {acct['label']}: {exc}")

        # EIP-4788 live beacon roots eth_call + storage check post-Cancun
        if blk >= first_beacon_root:
            try:
                expected = parse_data(hdr.get("parentBeaconBlockRoot"))
                slot = hex(beacon_root_slot(hdr))
                call = {"to": MAINNET_BEACON_ROOTS, "data": word32_hex(parse_quantity(hdr["timestamp"]))}
                stor = rpc_call(rpc_url, "eth_getStorageAt", [MAINNET_BEACON_ROOTS, slot, bhex], timeout=rpc_timeout)
                if parse_data(stor) != expected:
                    raise ValueError("storage != parentBeaconBlockRoot")
                call_out = rpc_call(rpc_url, "eth_call", [call, bhex], timeout=rpc_timeout)
                if parse_data(call_out) != expected:
                    raise ValueError("eth_call != parentBeaconBlockRoot")
                rep.flat_state_checks += 2
            except Exception as exc:
                rep.failures.append(f"block {blk} EIP-4788 check failed: {exc}")
    rep.timings_sec["flat_state"] = round(time.monotonic() - t1, 3)

    # 3. Standalone cryptographic EIP-1186 proof checks across all proof heights
    t2 = time.monotonic()
    for blk in proof_heights:
        try:
            hdr = fetch_header_via_rpc(rpc_url, blk, timeout=rpc_timeout)
        except Exception as exc:
            rep.failures.append(f"proof header {blk}: {exc}")
            continue

        # Choose lightweight, high-signal accounts (avoid giant >1M-slot full storage trie rebuilds)
        proof_targets: list[tuple[str, list[int]]] = []
        if network.lower() == "mainnet":
            proof_targets.append((MAINNET_VITALIK, []))
            if blk >= first_beacon_root:
                proof_targets.append((MAINNET_BEACON_ROOTS, [beacon_root_slot(hdr)]))
            elif blk >= 11_184_524:
                proof_targets.append((MAINNET_DEPOSIT, [0]))
            else:
                proof_targets.append((MAINNET_EF, []))
        else:
            if blk >= first_beacon_root:
                proof_targets.append((MAINNET_BEACON_ROOTS, [beacon_root_slot(hdr)]))
            else:
                proof_targets.append(("0x0000000000000000000000000000000000000000", []))

        for addr, slots in proof_targets:
            try:
                pc, rm = verify_account_and_storage_proof(
                    rpc_url=rpc_url,
                    block_num=blk,
                    header=hdr,
                    address=addr,
                    storage_slots=slots,
                    timeout=rpc_timeout,
                    reference_rpc=reference_rpc,
                )
                rep.proof_checks += pc
                rep.reference_matches += rm
            except Exception as exc:
                rep.failures.append(f"EIP-1186 proof block {blk} {addr}: {exc}")
    rep.timings_sec["proofs"] = round(time.monotonic() - t2, 3)

    # 4. Negative temporal isolation check across durable cut or tip
    t3 = time.monotonic()
    iso_base = durable_block if durable_block + 1 <= live_tip else max(from_block, live_tip - 1)
    if iso_base + 1 > live_tip:
        rep.temporal_isolation_skipped = f"no block after {iso_base}"
    elif iso_base + 1 < first_beacon_root:
        rep.temporal_isolation_skipped = f"block {iso_base + 1} is before Cancun"
    else:
        rep.temporal_isolation_passed = False
        try:
            hdr_next = fetch_header_via_rpc(rpc_url, iso_base + 1, timeout=rpc_timeout)
            expected_next = parse_data(hdr_next.get("parentBeaconBlockRoot"))
            slot = hex(beacon_root_slot(hdr_next))
            v_prev, v_next = (
                parse_data(rpc_call(rpc_url, "eth_getStorageAt", [MAINNET_BEACON_ROOTS, slot, hex(b)], timeout=rpc_timeout))
                for b in (iso_base, iso_base + 1)
            )
            if v_prev == v_next:
                raise ValueError(f"slot {slot} identical (0x{v_prev.hex()})")
            if v_next != expected_next:
                raise ValueError(f"0x{v_next.hex()} != {hdr_next['parentBeaconBlockRoot']}")
            rep.temporal_isolation_passed = True
        except Exception as exc:
            rep.failures.append(f"temporal isolation failed at {iso_base}->{iso_base + 1}: {exc}")
    rep.timings_sec["temporal_isolation"] = round(time.monotonic() - t3, 3)

    # 5. Chain History cryptographic validation (when history was requested/mounted)
    selected_history_segs = resolve_expected_history_segments(manifest, durable_block, history_profile)
    if not selected_history_segs and history_requested(history_profile):
        rep.failures.append(f"history {history_profile!r} was requested, but no segment of the manifest has any of it")
    if selected_history_segs:
        expected_oldest = int(selected_history_segs[0]["from_block"])
        # Collect boundary heights across mounted history segments (first 2, mid, last 2) + durable cut + live tip.
        sample_segs = selected_history_segs[:2] + [selected_history_segs[len(selected_history_segs) // 2]] + selected_history_segs[-2:]
        hist_heights_set: set[int] = {durable_block, live_tip}
        for hseg in sample_segs:
            fb = int(hseg["from_block"])
            tb = int(hseg["to_block"])
            if fb >= expected_oldest:
                hist_heights_set.add(fb)
            if tb <= live_tip:
                hist_heights_set.add(tb)
        hist_heights = sorted(b for b in hist_heights_set if expected_oldest <= b <= live_tip)
        t4 = time.monotonic()
        try:
            expected_hashes = manifest_block_hashes(selected_history_segs)
        except (KeyError, ValueError) as exc:
            expected_hashes = {}
            rep.failures.append(f"history segments of the manifest: {type(exc).__name__}: {exc}")
        hc, hfail = verify_chain_history_heights(
            rpc_url,
            hist_heights,
            timeout=rpc_timeout,
            expected_oldest=expected_oldest,
            oldest_state=from_block,
            expected_hashes=expected_hashes,
        )
        rep.history_checks += hc
        rep.failures.extend(hfail)
        rep.timings_sec["chain_history"] = round(time.monotonic() - t4, 3)

    for name in ("anchor_checks", "flat_state_checks", "proof_checks"):
        if getattr(rep, name) == 0:
            rep.failures.append(f"no {name} passed")
    rep.timings_sec["total_live_validation"] = round(time.monotonic() - t_total, 3)
    # These are printed, logged and posted, and errors can quote the URL, which can hold a key.
    rep.failures = [redact(failure, url_secrets(reference_rpc)) for failure in rep.failures]
    rep.passed = len(rep.failures) == 0
    return rep


def check_archive_coverage(stats: str, from_block: int, durable_block: int) -> str:
    """The archived blocks that ``ethrex archive stats`` prints. Raise unless they go from
    `from_block`, or before it, to the last block whose state is on disk, and that is not below
    the snapshot's."""
    def numbers(pattern: str) -> Optional[list[int]]:
        found = re.findall(pattern, stats, re.MULTILINE)
        if len(found) > 1:
            raise ValueError(f"archive stats has more than one line like {pattern!r}")
        return [int(number) for number in re.findall(r"\d+", found[0])] if found else None

    archived = numbers(r"^archived blocks +(\d+\.\.=\d+)$")
    if archived is None:
        # With no block archived yet, it serves the one it starts from.
        archived = numbers(r"^archived blocks +none yet; serves from block (\d+)$")
    edge = numbers(r"^disk edge block +(\d+)$")
    if archived is None or edge is None:
        raise ValueError("archive stats does not tell the archived blocks or the disk edge block")
    lowest, highest, edge = archived[0], archived[-1], edge[0]
    if lowest > from_block or highest < edge or edge < durable_block:
        raise ValueError(
            f"archive has blocks {lowest}..={highest} with the state of block {edge} on disk, "
            f"expected from {from_block} at most, to that block, and it to be {durable_block} at least"
        )
    return f"{lowest}..={highest}"


# ---------------------------------------------------------------------------
# Managed Node Lifecycle & Loop Runner
# ---------------------------------------------------------------------------

MARKER_NAME = ".ethrex_multisync_disposable"
NODE_LOCK_NAME = ".ethrex_datadir.lock"
MARKER_TEXT = """\
Everything else in this directory is deleted at the start of every cycle of
archive_snapshot_multisync.py. It wipes no directory without this file.
"""


class WipeRefused(Exception):
    """The datadir may hold something that is not this loop's. Nothing in it was changed."""


class DisposableDatadir:
    """The datadir of the loop, which is wiped at the start of every cycle.

    Only a directory with a marker file in it is wiped, and only an empty or new directory gets
    one, so the data of another node is never deleted by mistake. The marker outlives every
    wipe. It is also what the loop holds a lock on, so that two of them never share a datadir.
    """

    def __init__(self, datadir: str) -> None:
        self.path = Path(datadir)
        self._marker = self.path / MARKER_NAME
        self._handle: Optional[int] = None

    def __enter__(self) -> DisposableDatadir:
        self._check_path()
        if not self.path.exists() or not any(self.path.iterdir()):
            self.path.mkdir(parents=True, exist_ok=True)
            # Another loop can have created it since.
            with contextlib.suppress(FileExistsError), self._marker.open("x") as fh:
                fh.write(MARKER_TEXT)
        self._check_marker()
        handle = os.open(self._marker, os.O_RDWR | os.O_NOFOLLOW)
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            os.close(handle)
            raise WipeRefused(f"another multisync loop is using {self.path}") from None
        self._handle = handle
        return self

    def __exit__(self, *_exc: Any) -> None:
        os.close(self._handle)
        self._handle = None

    def _check_path(self) -> None:
        """Refuse root, the home directory, what contains it, and shallow system paths."""
        resolved, home = self.path.resolve(), Path.home().resolve()
        if resolved in (home, *home.parents) or len(resolved.parts) < 3:
            raise WipeRefused(f"refusing to wipe unsafe datadir path: {resolved}")
        if self.path.is_symlink():
            raise WipeRefused(f"refusing to wipe {self.path}: it is a symlink")
        if self.path.exists() and not self.path.is_dir():
            raise WipeRefused(f"refusing to wipe {self.path}: it is not a directory")

    def _check_marker(self) -> None:
        try:
            marked = stat.S_ISREG(self._marker.lstat().st_mode)
        except FileNotFoundError:
            marked = False
        if not marked:
            raise WipeRefused(
                f"refusing to wipe {self.path}: it is not empty and has no {MARKER_NAME} file, so "
                "it may belong to a node. Use an empty or new directory, or create that file if "
                "everything in there can be deleted"
            )

    def wipe(self) -> None:
        """Delete everything but the marker."""
        self._check_path()
        self._check_marker()
        if not os.path.samestat(os.fstat(self._handle), self._marker.lstat()):
            raise WipeRefused(f"{self._marker} was replaced since this loop locked it")
        with self._node_locks():
            for entry in list(os.scandir(self.path)):
                if entry.name == MARKER_NAME:
                    continue
                if entry.is_dir(follow_symlinks=False):
                    shutil.rmtree(entry.path)
                else:
                    os.unlink(entry.path)

    @contextlib.contextmanager
    def _node_locks(self) -> Iterator[None]:
        """Hold the lock of every node that has its files here, so that none is running.

        A node locks the directory with its files: the datadir itself or, for a public network,
        the subdirectory with the name of the network.
        """
        handles = []
        try:
            for lock in (self.path / NODE_LOCK_NAME, *self.path.glob(f"*/{NODE_LOCK_NAME}")):
                try:
                    handles.append(os.open(lock, os.O_RDWR))
                    fcntl.flock(handles[-1], fcntl.LOCK_EX | fcntl.LOCK_NB)
                except FileNotFoundError:
                    continue
                except BlockingIOError:
                    raise WipeRefused(
                        f"refusing to wipe {self.path}: a running node holds {lock}"
                    ) from None
            yield
        finally:
            for handle in handles:
                os.close(handle)


def stop_process_gracefully(proc: subprocess.Popen[Any], timeout_sec: int = 90) -> int:
    if proc.poll() is not None:
        return proc.returncode
    proc.send_signal(signal.SIGINT)
    deadline = time.monotonic() + timeout_sec
    while time.monotonic() < deadline:
        rc = proc.poll()
        if rc is not None:
            return rc
        time.sleep(0.5)
    proc.terminate()
    try:
        return proc.wait(timeout=15)
    except subprocess.TimeoutExpired:
        proc.kill()
        return proc.wait()


def build_live_ethrex_cmd(args: argparse.Namespace) -> list[str]:
    cmd = [
        str(args.ethrex_bin),
        "--network", args.network,
        "--datadir", str(args.datadir),
        "--storage-backend", "ethrexdb",
        "--syncmode", "full",
        "--archive",
        "--archive.mode", args.archive_mode,
        "--archive.trie-stride", str(args.trie_stride),
    ]
    if getattr(args, "history", "none").lower() in ("none", "off", ""):
        cmd += ["--history.chain", "off", "--history.transactions", "0"]
    cmd += [
        "--code-cache-size", str(args.code_cache_size),
        "--rocksdb.block-cache-size", str(args.rocksdb_block_cache_size),
        "--http.addr", args.http_addr,
        "--http.port", str(args.http_port),
        "--http.api", "eth,net,web3,debug",
        "--authrpc.addr", args.authrpc_addr,
        "--authrpc.port", str(args.authrpc_port),
        "--authrpc.jwtsecret", str(args.jwt_secret),
        "--p2p.port", str(args.p2p_port),
        "--discovery.port", str(args.p2p_port),
        "--log.level", args.log_level,
    ]
    if args.metrics_port > 0:
        cmd += ["--metrics", "--metrics.addr", args.metrics_addr, "--metrics.port", str(args.metrics_port)]
    if args.extra_ethrex_args:
        cmd += args.extra_ethrex_args
    return cmd


def build_snapshot_sync_cmd(args: argparse.Namespace) -> list[str]:
    cmd = [
        str(args.ethrex_bin),
        "archive",
        "snapshot-sync",
        "--manifest-url", args.manifest_url,
        "--network", args.network,
        "--datadir", str(args.datadir),
        "--storage-backend", "ethrexdb",
        "--archive",
        "--archive.mode", args.archive_mode,
        "--archive.trie-stride", str(args.trie_stride),
        "--concurrency", str(args.concurrency),
        "--chunk-mib", str(args.chunk_mib),
    ]
    if args.manifest_sha256:
        cmd += ["--manifest-sha256", args.manifest_sha256]
    if args.from_fork:
        cmd += ["--from-fork", args.from_fork]
    elif args.from_block is not None:
        cmd += ["--from-block", str(args.from_block)]
    if args.state_only:
        cmd += ["--state-only"]
    if getattr(args, "history", "none").lower() not in ("none", "off", ""):
        cmd += ["--history", args.history]
    return cmd


def run_single_cycle(
    args: argparse.Namespace, disposable: DisposableDatadir, run_count: int, run_id: str
) -> dict[str, Any]:
    run_dir = Path(args.logs_dir) / f"run_{run_id}"
    run_dir.mkdir(parents=True, exist_ok=True)
    telemetry_path = run_dir / "telemetry.jsonl"
    rpc_url = f"http://{args.rpc_host}:{args.http_port}"

    summary: dict[str, Any] = {
        "run_count": run_count,
        "run_id": run_id,
        "hostname": socket.gethostname(),
        "network": args.network,
        "manifest_url": args.manifest_url,
        "started_at": utc_now_iso(),
        "status": "failed",
        "error": None,
        "timings_sec": {},
        "telemetry": {"max_rss_mib": 0.0, "el_disk_gib": 0.0},
        "blocks": {},
        "validation": None,
    }

    def record_telemetry(phase: str, pid: Optional[int], block_num: Optional[int] = None) -> None:
        sample: dict[str, Any] = {
            "ts": utc_now_iso(),
            "phase": phase,
            "block": block_num,
            "free_gib": round(free_disk_gib(Path(args.datadir)), 2),
        }
        if pid is not None:
            st = sample_process_stats(pid)
            sample.update(st)
            if st["rss_mib"] and st["rss_mib"] > summary["telemetry"]["max_rss_mib"]:
                summary["telemetry"]["max_rss_mib"] = st["rss_mib"]
        with telemetry_path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(sample) + "\n")

    # ------------------------------------------------------------------
    # Preflight
    # ------------------------------------------------------------------
    ethrex_bin = Path(args.ethrex_bin)
    if not ethrex_bin.is_file() or not os.access(ethrex_bin, os.X_OK):
        summary["error"] = f"ethrex binary not executable: {ethrex_bin}"
        return summary
    if not Path(args.jwt_secret).is_file():
        summary["error"] = f"JWT secret file missing: {args.jwt_secret}"
        return summary

    manifest = http_get_json(args.manifest_url, timeout=30)
    state_snaps = manifest.get("state_snapshots", [])
    if not state_snaps:
        summary["error"] = "manifest has no state_snapshots"
        return summary
    durable_block = max(int(s["to_block"]) for s in state_snaps)
    summary["blocks"]["durable_snapshot_block"] = durable_block

    datadir = Path(args.datadir)
    try:
        disposable.wipe()
    except WipeRefused as exc:
        summary["error"] = str(exc)
        # The next cycle would be refused as well.
        summary["fatal"] = True
        return summary
    avail_gib = free_disk_gib(datadir)
    if avail_gib < args.min_free_gib:
        summary["error"] = f"insufficient disk space: {avail_gib:.1f} GiB free < {args.min_free_gib:.1f} GiB required"
        return summary

    # ------------------------------------------------------------------
    # Stage 1: Snapshot Sync from zero
    # ------------------------------------------------------------------
    print(f"[{utc_now_iso()}] Run #{run_count} ({run_id}) Stage 1/4: archive snapshot-sync from zero -> #{durable_block}", flush=True)
    snap_cmd = build_snapshot_sync_cmd(args)
    # The nodes have no use for the reference RPC and the webhooks.
    node_env = scrubbed_environ()

    t_snap_start = time.monotonic()
    snap_log = run_dir / "snapshot_sync.log"
    with snap_log.open("w", encoding="utf-8") as lf:
        snap_proc = subprocess.Popen(snap_cmd, stdout=lf, stderr=subprocess.STDOUT, env=node_env)
        snap_deadline = t_snap_start + args.sync_timeout_min * 60
        while snap_proc.poll() is None:
            record_telemetry("snapshot_sync", snap_proc.pid)
            if time.monotonic() > snap_deadline:
                stop_process_gracefully(snap_proc, timeout_sec=30)
                summary["error"] = f"snapshot-sync exceeded timeout ({args.sync_timeout_min}m)"
                return summary
            time.sleep(args.telemetry_interval)
        snap_rc = snap_proc.returncode
    snap_elapsed = time.monotonic() - t_snap_start
    summary["timings_sec"]["snapshot_sync"] = round(snap_elapsed, 2)
    if snap_rc != 0:
        summary["error"] = f"snapshot-sync failed with exit code {snap_rc} (see {snap_log})"
        (run_dir / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
        return summary
    print(f"[{utc_now_iso()}] Stage 1 PASS in {fmt_duration(snap_elapsed)}", flush=True)

    # ------------------------------------------------------------------
    # Stage 2: Boot live archive node & catch up to tip
    # ------------------------------------------------------------------
    print(f"[{utc_now_iso()}] Stage 2/4: booting live archive node & catching up to tip", flush=True)
    live_cmd = build_live_ethrex_cmd(args)
    live_env = dict(node_env)
    if args.ethrexdb_cache_bytes:
        live_env["ETHREXDB_CACHE_BYTES"] = str(args.ethrexdb_cache_bytes)

    live_log = run_dir / "ethrex_live.log"
    live_fh = live_log.open("w", encoding="utf-8")
    live_proc = subprocess.Popen(live_cmd, stdout=live_fh, stderr=subprocess.STDOUT, env=live_env)
    keep_running_on_error = False
    try:
        t_catchup_start = time.monotonic()
        catchup_deadline = t_catchup_start + args.catchup_timeout_min * 60
        tip_reached_block: Optional[int] = None
        while True:
            if live_proc.poll() is not None:
                summary["error"] = f"live ethrex exited prematurely during catch-up (rc={live_proc.returncode})"
                return summary
            ok_sync, syncing = try_rpc_call(rpc_url, "eth_syncing", timeout=5)
            ok_blk, blk_hex = try_rpc_call(rpc_url, "eth_blockNumber", timeout=5)
            blk_num = hex_to_int(blk_hex) if ok_blk and isinstance(blk_hex, str) else None
            record_telemetry("catchup", live_proc.pid, blk_num)
            if ok_sync and syncing is False and blk_num is not None and blk_num > durable_block:
                # Confirm the head header timestamp is fresh (proves CL connected and EL
                # actually caught up to the live tip rather than sitting pre-FCU at the snapshot).
                try:
                    hdr_tip = fetch_header_via_rpc(rpc_url, blk_num, timeout=10)
                    tip_age_sec = time.time() - hex_to_int(hdr_tip["timestamp"])
                except Exception:
                    tip_age_sec = float("inf")
                if tip_age_sec <= args.max_tip_age_sec:
                    tip_reached_block = blk_num
                    break
            if time.monotonic() > catchup_deadline:
                keep_running_on_error = True
                summary["error"] = f"catch-up to tip timed out after {args.catchup_timeout_min}m (last block={blk_num})"
                return summary
            time.sleep(args.check_interval)

        catchup_elapsed = time.monotonic() - t_catchup_start
        summary["timings_sec"]["catchup"] = round(catchup_elapsed, 2)
        summary["timings_sec"]["total_to_tip"] = round(snap_elapsed + catchup_elapsed, 2)
        summary["blocks"]["tip_reached_block"] = tip_reached_block
        print(
            f"[{utc_now_iso()}] Stage 2 PASS: synced to #{tip_reached_block} "
            f"(catch-up {fmt_duration(catchup_elapsed)}, total {fmt_duration(snap_elapsed + catchup_elapsed)})",
            flush=True,
        )

        # ------------------------------------------------------------------
        # Stage 3: Soak at the tip for 30 minutes (default 1800s)
        # ------------------------------------------------------------------
        print(
            f"[{utc_now_iso()}] Stage 3/4: soaking at tip for {fmt_duration(args.tip_soak_seconds)} "
            f"(stall timeout {args.block_stall_timeout_sec}s)",
            flush=True,
        )
        t_soak_start = time.monotonic()
        last_block = tip_reached_block
        last_advance_ts = t_soak_start
        last_status_ts = 0.0
        syncing_strikes = 0
        while True:
            if live_proc.poll() is not None:
                summary["error"] = f"live ethrex crashed during tip soak (rc={live_proc.returncode})"
                return summary
            now = time.monotonic()
            ok_sync, syncing = try_rpc_call(rpc_url, "eth_syncing", timeout=10)
            ok_blk, blk_hex = try_rpc_call(rpc_url, "eth_blockNumber", timeout=10)
            if not ok_blk or not isinstance(blk_hex, str):
                if now - last_advance_ts > args.block_stall_timeout_sec:
                    keep_running_on_error = True
                    summary["error"] = "RPC unresponsive beyond stall timeout during tip soak"
                    return summary
                time.sleep(args.check_interval)
                continue
            cur_block = hex_to_int(blk_hex)
            if ok_sync and syncing is not False:
                syncing_strikes += 1
                if syncing_strikes >= 3:
                    keep_running_on_error = True
                    summary["error"] = f"node fell back to eth_syncing={syncing} during tip soak at #{cur_block}"
                    return summary
            else:
                syncing_strikes = 0
            if cur_block > last_block:
                last_block = cur_block
                last_advance_ts = now
            elif now - last_advance_ts > args.block_stall_timeout_sec:
                keep_running_on_error = True
                summary["error"] = f"block head stalled at #{last_block} for >{args.block_stall_timeout_sec}s"
                return summary

            record_telemetry("tip_soak", live_proc.pid, cur_block)
            if now - last_status_ts >= 60.0:
                rem = max(0.0, args.tip_soak_seconds - (now - t_soak_start))
                print(
                    f"  [soak] block=#{cur_block} (+{cur_block - tip_reached_block}) "
                    f"remaining={fmt_duration(rem)}",
                    flush=True,
                )
                last_status_ts = now
            if now - t_soak_start >= args.tip_soak_seconds:
                break
            time.sleep(args.check_interval)

        if last_block <= tip_reached_block:
            keep_running_on_error = True
            summary["error"] = f"zero blocks advanced during {args.tip_soak_seconds}s tip soak (stuck at #{last_block})"
            return summary

        summary["timings_sec"]["tip_soak"] = round(time.monotonic() - t_soak_start, 2)
        summary["blocks"]["post_soak_block"] = last_block
        summary["blocks"]["soak_blocks_advanced"] = last_block - tip_reached_block
        summary["telemetry"]["el_disk_gib"] = round(dir_size_bytes(datadir) / (1024.0 ** 3), 2)
        print(
            f"[{utc_now_iso()}] Stage 3 PASS: advanced +{last_block - tip_reached_block} blocks "
            f"to #{last_block} ({summary['telemetry']['el_disk_gib']} GiB EL)",
            flush=True,
        )

        # ------------------------------------------------------------------
        # Stage 4: End-to-End Archive Validation Gate
        # ------------------------------------------------------------------
        print(f"[{utc_now_iso()}] Stage 4/4: running end-to-end Archive Validation Gate", flush=True)
        effective_from = 0
        if args.state_only:
            effective_from = durable_block
        elif args.from_block is not None:
            effective_from = args.from_block
        elif args.from_fork:
            effective_from = int(manifest.get("forks", {}).get(args.from_fork.lower(), 0))

        val = run_live_validation_gate(
            rpc_url=rpc_url,
            network=args.network,
            manifest=manifest,
            durable_block=durable_block,
            live_tip=last_block,
            stride=args.trie_stride,
            from_block=effective_from,
            reference_rpc=args.reference_rpc,
            rpc_timeout=args.rpc_timeout,
            max_proof_heights=args.max_proof_heights,
            history_profile=args.history,
        )
        if not val.passed:
            keep_running_on_error = True
            summary["validation"] = dataclasses.asdict(val)
            summary["error"] = f"live archive validation failed ({len(val.failures)} failure(s)): {val.failures[0]}"
            return summary

        # Stage 4e: Graceful SIGINT shutdown -> archive stats -> optional offline verify -> restart recovery
        t_shut = time.monotonic()
        rc = stop_process_gracefully(live_proc, timeout_sec=90)
        val.timings_sec["graceful_shutdown"] = round(time.monotonic() - t_shut, 3)
        live_fh.flush()
        if rc != 0:
            val.failures.append(f"graceful SIGINT shutdown exited with rc={rc}")
            val.passed = False
            summary["validation"] = dataclasses.asdict(val)
            summary["error"] = val.failures[-1]
            return summary

        # Verify `ethrex archive stats` on cleanly closed DB
        try:
            stats_out = subprocess.check_output(
                [
                    str(ethrex_bin), "archive", "stats",
                    "--network", args.network,
                    "--datadir", str(datadir),
                    "--storage-backend", "ethrexdb",
                    "--archive",
                    "--archive.mode", args.archive_mode,
                    "--archive.trie-stride", str(args.trie_stride),
                ],
                stderr=subprocess.STDOUT,
                timeout=60,
                env=node_env,
            ).decode(errors="replace")
            (run_dir / "archive_stats.txt").write_text(stats_out, encoding="utf-8")
            val.archive_stats_summary = " | ".join(
                line.strip() for line in stats_out.splitlines() if line.strip()
            )[:400]
            check_archive_coverage(stats_out, effective_from, durable_block)
        except Exception as exc:
            val.failures.append(f"archive stats failed: {exc}")
            val.passed = False
            summary["validation"] = dataclasses.asdict(val)
            summary["error"] = val.failures[-1]
            return summary

        # Optional offline `ethrex archive verify --state-only --sample N`
        if args.offline_verify_sample > 0:
            t_off = time.monotonic()
            verify_log = run_dir / "archive_verify.log"
            v_proc = subprocess.run(
                [
                    str(ethrex_bin), "archive", "verify",
                    "--network", args.network,
                    "--datadir", str(datadir),
                    "--storage-backend", "ethrexdb",
                    "--archive",
                    "--archive.mode", args.archive_mode,
                    "--archive.trie-stride", str(args.trie_stride),
                    "--state-only",
                    "--from", str(effective_from),
                    "--sample", str(args.offline_verify_sample),
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=1800,
                env=node_env,
            )
            verify_log.write_text(v_proc.stdout, encoding="utf-8")
            val.timings_sec["offline_verify"] = round(time.monotonic() - t_off, 3)
            if v_proc.returncode != 0:
                val.failures.append(f"offline archive verify failed (rc={v_proc.returncode})")
                val.passed = False
                summary["validation"] = dataclasses.asdict(val)
                summary["error"] = val.failures[-1]
                return summary

        # Restart live node & verify fast recovery + post-restart historical & tip proofs
        live_fh.close()
        live_restart_log = run_dir / "ethrex_restart.log"
        live_fh = live_restart_log.open("w", encoding="utf-8")
        t_rec = time.monotonic()
        live_proc = subprocess.Popen(live_cmd, stdout=live_fh, stderr=subprocess.STDOUT, env=live_env)
        rec_deadline = t_rec + 180
        recovered_block: Optional[int] = None
        while time.monotonic() < rec_deadline:
            if live_proc.poll() is not None:
                val.failures.append(f"node crashed on restart (rc={live_proc.returncode})")
                val.passed = False
                summary["validation"] = dataclasses.asdict(val)
                summary["error"] = val.failures[-1]
                return summary
            ok_sync, syncing = try_rpc_call(rpc_url, "eth_syncing", timeout=5)
            ok_blk, blk_hex = try_rpc_call(rpc_url, "eth_blockNumber", timeout=5)
            if ok_sync and syncing is False and ok_blk and isinstance(blk_hex, str):
                b = hex_to_int(blk_hex)
                if b >= last_block:
                    recovered_block = b
                    break
            time.sleep(2)
        if recovered_block is None:
            keep_running_on_error = True
            val.failures.append("node did not recover to synced tip within 180s after restart")
            val.passed = False
            summary["validation"] = dataclasses.asdict(val)
            summary["error"] = val.failures[-1]
            return summary

        val.restart_recovery_sec = round(time.monotonic() - t_rec, 2)
        for post_blk in sorted({effective_from, recovered_block}):
            hdr_p = fetch_header_via_rpc(rpc_url, post_blk, timeout=args.rpc_timeout)
            addr_p = MAINNET_VITALIK if args.network.lower() == "mainnet" else MAINNET_BEACON_ROOTS
            pc, _ = verify_account_and_storage_proof(
                rpc_url=rpc_url,
                block_num=post_blk,
                header=hdr_p,
                address=addr_p,
                storage_slots=[],
                timeout=args.rpc_timeout,
            )
            val.post_restart_checks += pc

        val.passed = len(val.failures) == 0
        summary["validation"] = dataclasses.asdict(val)
        if not val.passed:
            keep_running_on_error = True
            summary["error"] = f"post-restart validation failed: {val.failures[0]}"
            return summary

        summary["status"] = "success"
        summary["finished_at"] = utc_now_iso()
        print(
            f"[{utc_now_iso()}] Stage 4 PASS: anchors={val.anchor_checks} flat={val.flat_state_checks} "
            f"proofs={val.proof_checks} isolation={isolation_outcome(summary['validation'])} "
            f"restart={val.restart_recovery_sec}s post_restart={val.post_restart_checks}",
            flush=True,
        )
        return summary
    finally:
        # A node left running for inspection would keep the next cycle from wiping its datadir.
        keep_running = keep_running_on_error and not args.continue_on_failure
        if not keep_running and live_proc.poll() is None:
            stop_process_gracefully(live_proc, timeout_sec=90)
        live_fh.close()
        (run_dir / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")


def append_run_history(logs_dir: Path, summary: dict[str, Any]) -> None:
    logs_dir.mkdir(parents=True, exist_ok=True)
    hist = logs_dir / "run_history.log"
    icon = "PASS" if summary["status"] == "success" else "FAIL"
    t = summary.get("timings_sec", {})
    b = summary.get("blocks", {})
    v = summary.get("validation") or {}
    line = (
        f"[{summary.get('finished_at') or utc_now_iso()}] "
        f"Run #{summary['run_count']} ({summary['run_id']}) {icon} "
        f"net={summary['network']} snap={fmt_duration(t.get('snapshot_sync', 0))} "
        f"catchup={fmt_duration(t.get('catchup', 0))} "
        f"soak=+{b.get('soak_blocks_advanced', 0)}blk "
        f"disk={summary.get('telemetry', {}).get('el_disk_gib', 0)}GiB "
        f"peak_rss={summary.get('telemetry', {}).get('max_rss_mib', 0)}MiB "
        f"checks=(flat={v.get('flat_state_checks', 0)},proofs={v.get('proof_checks', 0)},"
        f"isolation={isolation_outcome(v)},"
        f"restart={v.get('restart_recovery_sec', '-')}) "
        f"err={summary.get('error') or 'none'}\n"
    )
    with hist.open("a", encoding="utf-8") as fh:
        fh.write(line)


def next_run_count(logs_dir: Path) -> int:
    hist = logs_dir / "run_history.log"
    if not hist.exists():
        return 1
    count = 0
    for line in hist.read_text(encoding="utf-8").splitlines():
        if re.search(r"Run #\d+", line):
            count += 1
    return count + 1


# ---------------------------------------------------------------------------
# Built-in Self-Tests: offline, on temporary directories
# ---------------------------------------------------------------------------

def check_crypto_and_planner() -> None:
    # 1. Keccak-256 test vectors
    assert keccak256(b"").hex() == "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"
    assert keccak256(b"abc").hex() == "4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45"

    # 2. RLP round-trip
    sample = [b"", b"\x01", b"hello", [b"\x7f", b"\x80", b"x" * 70]]
    assert rlp_decode(rlp_encode(sample)) == sample

    # 3. MPT single-leaf inclusion, exclusion, and tamper rejection
    key_hash = keccak256(b"\x11" * 20)
    other_hash = keccak256(b"\x22" * 20)
    compact_leaf_path = bytes([0x20]) + key_hash  # even leaf (flags=2, pad=0) + 64 nibbles
    leaf_val = rlp_encode([b"\x01", b"\x02\x00", EMPTY_TRIE_ROOT, EMPTY_CODE_HASH])
    leaf_node = rlp_encode([compact_leaf_path, leaf_val])
    root = keccak256(leaf_node)
    proof_hex = ["0x" + leaf_node.hex()]

    assert verify_mpt_proof(root, key_hash, proof_hex) == leaf_val
    assert verify_mpt_proof(root, other_hash, proof_hex) is None

    # Tampered root MUST fail closed
    bad_root = bytes([root[0] ^ 0xFF]) + root[1:]
    try:
        verify_mpt_proof(bad_root, key_hash, proof_hex)
    except ValueError:
        pass
    else:
        raise AssertionError("tampered root was not rejected")

    # 3b. Ordered trie root (empty, single, multi-item) & 2048-bit logsBloom self-tests
    assert compute_ordered_trie_root([]) == EMPTY_TRIE_ROOT
    r1 = compute_ordered_trie_root([b"a", b"b", b"c"])
    r2 = compute_ordered_trie_root([b"a", b"b", b"d"])
    assert len(r1) == 32 and r1 != r2 and r1 != EMPTY_TRIE_ROOT
    bloom_empty = compute_logs_bloom([])
    assert bloom_empty == bytes(256)
    bloom_one = compute_logs_bloom([{"address": "0x" + "11" * 20, "topics": ["0x" + "22" * 32]}])
    assert len(bloom_one) == 256 and bloom_one != bloom_empty

    # 4. Deterministic height selection covers genesis, seams, durable, durable+1, tip
    fake_manifest = {
        "forks": {"genesis": 0, "london": 12_965_000, "merge": 15_537_394, "cancun": 19_426_587, "osaka": 23_935_694},
        "archive_segments": [
            {"from_block": 0, "to_block": 23_928_888},
            {"from_block": 23_928_888, "to_block": 26_675_588},
        ],
    }
    flat_h, proof_h = build_validation_heights(fake_manifest, 26_675_588, 26_676_500, 4096)
    for req in (0, 23_928_888, 26_675_588, 26_675_589, 26_676_500):
        assert req in flat_h and req in proof_h, f"missing required height {req}"
    assert len(proof_h) <= 16


class CryptoAndPlannerTest(unittest.TestCase):
    def test_keccak_rlp_mpt_bloom_and_height_planner(self) -> None:
        check_crypto_and_planner()


class HttpTest(unittest.TestCase):
    """The snapshot server decides what the loop is told, not where it goes or how much it reads."""

    def serve(self, answer: Any) -> str:
        return serve_http(self, answer)

    @staticmethod
    def send(body: bytes) -> Any:
        def answer(request: Any) -> None:
            request.send_response(200)
            request.end_headers()
            with contextlib.suppress(OSError):
                request.wfile.write(body)

        return answer

    def test_a_redirect_is_not_followed(self) -> None:
        elsewhere = self.serve(self.send(b'{"from": "elsewhere"}'))
        self.assertEqual(http_get_json(elsewhere), {"from": "elsewhere"})

        def redirect(request: Any) -> None:
            request.send_response(302)
            request.send_header("Location", elsewhere)
            request.end_headers()

        for ask in (http_get_json, lambda url: rpc_call(url, "eth_blockNumber")):
            with self.assertRaises(urllib.error.HTTPError) as caught:
                ask(self.serve(redirect))
            self.assertEqual(caught.exception.code, 302)
            caught.exception.close()

    def test_an_endless_answer_is_not_read_to_the_end(self) -> None:
        url = self.serve(self.send(b'"' + b"x" * 100 + b'"'))
        with unittest.mock.patch.object(sys.modules[__name__], "MAX_MANIFEST_BYTES", 101):
            with self.assertRaisesRegex(RuntimeError, "over 101 bytes"):
                http_get_json(url)
        with unittest.mock.patch.object(sys.modules[__name__], "MAX_MANIFEST_BYTES", 102):
            self.assertEqual(http_get_json(url), "x" * 100)

        body = b'{"result": "0x1"}'
        url = self.serve(self.send(body))
        with unittest.mock.patch.object(sys.modules[__name__], "MAX_RPC_BYTES", len(body) - 1):
            with self.assertRaisesRegex(RuntimeError, f"over {len(body) - 1} bytes"):
                rpc_call(url, "eth_blockNumber")
        with unittest.mock.patch.object(sys.modules[__name__], "MAX_RPC_BYTES", len(body)):
            self.assertEqual(rpc_call(url, "eth_blockNumber"), "0x1")


class DatadirTest(unittest.TestCase):
    def setUp(self) -> None:
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name).resolve()
        self.datadir = self.root / "data" / "el"
        self.marker = self.datadir / MARKER_NAME

    def fill(self) -> None:
        """Put the files of a node into the datadir, which need not exist."""
        for name in (
            "mainnet/archive/000012.sst",
            "mainnet/ethrexdb.dat",
            "mainnet/.snapshot_sync/journal.json",
            ".snapshot_sync/journal.json",
            "node.key",
        ):
            path = self.datadir / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(name)

    def tree(self) -> dict[str, Any]:
        found = {}
        for path in sorted(self.root.rglob("*")):
            info = path.lstat()
            found[str(path)] = (info.st_ino, info.st_mode, info.st_size, info.st_mtime_ns)
        return found

    def wipe(self) -> None:
        with DisposableDatadir(str(self.datadir)) as disposable:
            disposable.wipe()

    def assert_refused(self, message: str) -> None:
        before = self.tree()
        with self.assertRaisesRegex(WipeRefused, message):
            self.wipe()
        self.assertEqual(self.tree(), before, "a refusal must not change anything")

    def test_a_directory_with_unknown_contents_is_refused(self) -> None:
        self.fill()
        self.assert_refused(f"not empty and has no {MARKER_NAME} file")

        # Saying that everything can be deleted makes it a directory of the loop.
        self.marker.touch()
        self.wipe()
        self.assertEqual(os.listdir(self.datadir), [MARKER_NAME])

    def test_a_new_or_empty_directory_is_marked_and_the_marker_survives(self) -> None:
        for exists in (False, True):
            if exists:
                self.datadir.mkdir(parents=True)
            for _ in range(2):
                self.wipe()
                self.assertEqual(os.listdir(self.datadir), [MARKER_NAME])
                self.fill()
                (self.datadir / "link").symlink_to(self.root)
            shutil.rmtree(self.datadir)

    def test_an_interrupted_wipe_leaves_the_directory_marked(self) -> None:
        self.wipe()
        self.fill()

        def interrupted(_path: str) -> None:
            raise KeyboardInterrupt

        with unittest.mock.patch.object(shutil, "rmtree", interrupted):
            with self.assertRaises(KeyboardInterrupt):
                self.wipe()
        self.assertTrue((self.datadir / "mainnet").is_dir())
        self.assertTrue(self.marker.is_file())
        self.wipe()
        self.assertEqual(os.listdir(self.datadir), [MARKER_NAME])

    def test_symlinks_are_refused_and_never_followed(self) -> None:
        elsewhere = self.root / "elsewhere"
        elsewhere.mkdir()
        self.datadir.parent.mkdir()
        self.datadir.symlink_to(elsewhere)
        self.assert_refused("it is a symlink")
        (elsewhere / MARKER_NAME).touch()
        self.assert_refused("it is a symlink")
        self.datadir.unlink()

        self.datadir.mkdir()
        self.marker.symlink_to(elsewhere / MARKER_NAME)
        self.assert_refused("has no .* file")
        self.marker.unlink()

        (elsewhere / "ethrexdb.dat").write_text("precious")
        self.wipe()
        (self.datadir / "mainnet").symlink_to(elsewhere)
        self.wipe()
        self.assertEqual(os.listdir(self.datadir), [MARKER_NAME])
        self.assertEqual((elsewhere / "ethrexdb.dat").read_text(), "precious")

    def test_unsafe_paths_are_refused(self) -> None:
        home = self.root / "home" / "user"
        home.mkdir(parents=True)
        with unittest.mock.patch.object(Path, "home", return_value=home):
            for path in ("/", "/usr", str(home), str(home.parent), f"{home}/x/.."):
                with self.subTest(path=path):
                    self.datadir = Path(parse_args(["--datadir", path]).datadir)
                    with unittest.mock.patch.object(Path, "mkdir", side_effect=AssertionError):
                        with self.assertRaisesRegex(WipeRefused, "unsafe datadir path"):
                            self.wipe()
        self.datadir = self.root / "file"
        self.datadir.write_text("x")
        self.assert_refused("it is not a directory")

    def test_two_loops_cannot_share_a_datadir(self) -> None:
        with DisposableDatadir(str(self.datadir)) as first:
            self.fill()
            self.assert_refused("another multisync loop is using")
            first.wipe()
            self.assert_refused("another multisync loop is using")
            # The lock says nothing about a marker that took the place of the locked one.
            self.marker.unlink()
            self.marker.touch()
            self.fill()
            before = self.tree()
            with self.assertRaisesRegex(WipeRefused, "was replaced since"):
                first.wipe()
            self.assertEqual(self.tree(), before)
        self.wipe()

    def test_the_datadir_of_a_running_node_is_not_wiped(self) -> None:
        self.wipe()
        self.fill()
        (self.datadir / "hoodi").mkdir()
        for directory in (self.datadir, self.datadir / "mainnet", self.datadir / "hoodi"):
            lock = directory / NODE_LOCK_NAME
            with self.subTest(lock=lock), lock.open("w") as handle:
                fcntl.flock(handle, fcntl.LOCK_EX)
                self.assert_refused(f"a running node holds {re.escape(str(lock))}")
        self.wipe()
        self.assertEqual(os.listdir(self.datadir), [MARKER_NAME])


class StubNode:
    """A chain of a few blocks and the answers of an archive node that has it, proofs included."""

    SEAM, DURABLE, TIP = 5, 10, 12
    ZERO = "0x" + "00" * 20
    CODE = b"\x60\x00"

    def __init__(self) -> None:
        self.blocks: list[dict[str, Any]] = []
        self.raw_blocks: list[bytes] = []
        self.receipts: list[list[dict[str, Any]]] = []
        # Of each block: the accounts, as nonce, balance, storage and code; and its state trie.
        self.states: list[dict[str, tuple[int, int, dict[int, int], bytes]]] = []
        self.tries: list[tuple[bytes, list[str]]] = []
        for number in range(self.TIP + 1):
            self.add_block(number)
        forks = {"genesis": 0, "cancun": 0}
        segments = [self.boundary(0, self.SEAM), self.boundary(self.SEAM, self.DURABLE)]
        self.manifest = {
            "forks": forks,
            "archive_segments": segments,
            "state_snapshots": [self.boundary(0, self.DURABLE)],
            "chain_history_segments": [
                self.history(0, self.SEAM),
                self.history(self.SEAM + 1, self.DURABLE),
            ],
        }

    @staticmethod
    def trie(values: dict[bytes, bytes]) -> tuple[bytes, list[str]]:
        """The root of a trie of `values` by hashed key and all of its nodes, which are a proof of
        any key. It has a branch for every nibble that a trie would have an extension for."""
        nodes: list[str] = []

        def add(entries: list[tuple[list[int], bytes]], depth: int) -> bytes:
            if len(entries) == 1:
                node = [_pack_compact(entries[0][0][depth:], True), entries[0][1]]
            else:
                split = [[e for e in entries if e[0][depth] == nibble] for nibble in range(16)]
                node = [add(part, depth + 1) if part else b"" for part in split] + [b""]
            encoded = rlp_encode(node)
            nodes.append("0x" + encoded.hex())
            return keccak256(encoded)

        entries = [(_to_nibbles(key), value) for key, value in values.items()]
        return (add(entries, 0), nodes) if entries else (EMPTY_TRIE_ROOT, [])

    def storage_trie(self, storage: dict[int, int]) -> tuple[bytes, list[str]]:
        return self.trie(
            {keccak256(slot.to_bytes(32, "big")): rlp_encode(_rlp_encode_int(v)) for slot, v in storage.items()}
        )

    def boundary(self, first: int, last: int) -> dict[str, Any]:
        block = self.blocks[last]
        return {
            "from_block": first,
            "to_block": last,
            "block_hash": block["hash"],
            "state_root": block["stateRoot"],
        }

    def history(self, first: int, last: int) -> dict[str, Any]:
        return {
            "from_block": first,
            "to_block": last,
            "parent_hash": self.blocks[first]["parentHash"],
            "first_hash": self.blocks[first]["hash"],
            "block_hash": self.blocks[last]["hash"],
        }

    def add_block(self, number: int) -> None:
        timestamp = 1_000 + 12 * number
        beacon_root = keccak256(b"beacon root %d" % number) if number else bytes(32)
        storage = dict(self.states[-1][MAINNET_BEACON_ROOTS][2]) if number else {}
        if number:
            storage[timestamp % 8191 + 8191] = int.from_bytes(beacon_root, "big")
        state = {
            MAINNET_BEACON_ROOTS: (1, 0, storage, self.CODE),
            self.ZERO: (0, 1_000 + number, {}, b""),
        }
        accounts = {
            keccak256(hex_to_bytes(address)): rlp_encode(
                [_rlp_encode_int(nonce), _rlp_encode_int(balance), self.storage_trie(slots)[0], keccak256(code)]
            )
            for address, (nonce, balance, slots, code) in state.items()
        }
        self.states.append(state)
        self.tries.append(self.trie(accounts))

        # A legacy transaction and one with an envelope; the genesis block has none.
        filler = [_rlp_encode_int(number), b"\x11" * 40]
        txs = [filler, b"\x02" + rlp_encode(filler)] if number else []
        payloads = [tx if isinstance(tx, bytes) else rlp_encode(tx) for tx in txs]
        receipts = []
        for index in range(len(txs)):
            topics = ["0x" + keccak256(b"%d %d" % (number, index)).hex()]
            logs = [{"address": "0x" + "aa" * 20, "topics": topics, "data": "0x01"}]
            receipts.append(
                {
                    "type": hex(2 * index),
                    "status": "0x1",
                    "cumulativeGasUsed": hex(21_000 * (index + 1)),
                    "logsBloom": "0x" + compute_logs_bloom(logs).hex(),
                    "logs": logs,
                    "transactionIndex": hex(index),
                }
            )
        bloom = compute_logs_bloom([log for receipt in receipts for log in receipt["logs"]])
        roots = [
            self.tries[number][0],
            compute_ordered_trie_root(payloads),
            compute_ordered_trie_root([encode_rpc_receipt_consensus(r) for r in receipts]),
        ]
        parent = parse_data(self.blocks[-1]["hash"]) if number else bytes(32)
        header = [parent, keccak256(b"\xc0"), bytes(20), *roots, bloom, b""]
        header += [_rlp_encode_int(n) for n in (number, 30_000_000, 0, timestamp)]
        header += [b"", bytes(32), bytes(8), beacon_root]
        block_hash = "0x" + keccak256(rlp_encode(header)).hex()
        for receipt in receipts:
            receipt["blockHash"] = block_hash
        self.receipts.append(receipts)
        self.raw_blocks.append(rlp_encode([header, txs, []]))
        names = ("stateRoot", "transactionsRoot", "receiptsRoot")
        self.blocks.append(
            {
                "hash": block_hash,
                "parentHash": "0x" + parent.hex(),
                "number": hex(number),
                "timestamp": hex(timestamp),
                "logsBloom": "0x" + bloom.hex(),
                "parentBeaconBlockRoot": "0x" + beacon_root.hex(),
                "transactions": [
                    {
                        "hash": "0x" + keccak256(payload).hex(),
                        "blockHash": block_hash,
                        "transactionIndex": hex(index),
                    }
                    for index, payload in enumerate(payloads)
                ],
                **{name: "0x" + root.hex() for name, root in zip(names, roots)},
            }
        )

    def answer(self, method: str, params: list[Any]) -> Any:
        if method == "eth_capabilities":
            served = {"disabled": False, "oldestBlock": "0x0"}
            return {name: dict(served) for name in ("blocks", "receipts", "logs", "tx", "state")}
        if method in ("eth_getTransactionByHash", "eth_getTransactionReceipt"):
            for block, receipts in zip(self.blocks, self.receipts):
                for tx, receipt in zip(block["transactions"], receipts):
                    if tx["hash"] == params[0]:
                        return tx if method == "eth_getTransactionByHash" else receipt
            return None
        if method == "eth_getLogs":
            receipts = self.receipts[hex_to_int(params[0]["fromBlock"])]
            return [log for receipt in receipts for log in receipt["logs"]]
        if method == "eth_call":
            number, timestamp = hex_to_int(params[1]), hex_to_int(params[0]["data"])
            storage = self.states[number][MAINNET_BEACON_ROOTS][2]
            return word32_hex(storage[timestamp % 8191 + 8191])
        if method in ("eth_getHeaderByNumber", "eth_getBlockByNumber"):
            return self.blocks[hex_to_int(params[0])]
        if method == "eth_getBlockReceipts":
            return self.receipts[hex_to_int(params[0])]
        if method == "debug_getRawBlock":
            return "0x" + self.raw_blocks[hex_to_int(params[0])].hex()
        if method == "debug_getRawHeader":
            return "0x" + rlp_encode(rlp_decode(self.raw_blocks[hex_to_int(params[0])])[0]).hex()
        if method == "debug_traceBlockByNumber":
            return [{} for _ in self.receipts[hex_to_int(params[0])]]

        address, number = params[0], hex_to_int(params[-1])
        nonce, balance, storage, code = self.states[number][address]
        if method == "eth_getBalance":
            return hex(balance)
        if method == "eth_getTransactionCount":
            return hex(nonce)
        if method == "eth_getCode":
            return "0x" + code.hex()
        if method == "eth_getStorageAt":
            return word32_hex(storage.get(hex_to_int(params[1]), 0))
        assert method == "eth_getProof", method
        root, nodes = self.storage_trie(storage)
        return {
            "accountProof": self.tries[number][1],
            "balance": hex(balance),
            "nonce": hex(nonce),
            "codeHash": "0x" + keccak256(code).hex(),
            "storageHash": "0x" + root.hex(),
            "storageProof": [
                {"key": slot, "value": hex(storage.get(hex_to_int(slot), 0)), "proof": nodes}
                for slot in params[1]
            ],
        }


class GateTest(unittest.TestCase):
    """The validation gate against a node whose answers are all right but for one."""

    NODE, REFERENCE = "http://node", "http://reference"
    AFTER_SEAM = StubNode.SEAM + 1

    @classmethod
    def setUpClass(cls) -> None:
        # The same few nodes and codes are hashed for every answer that is changed.
        hashing = unittest.mock.patch.object(
            sys.modules[__name__], "keccak256", functools.lru_cache(maxsize=None)(keccak256)
        )
        hashing.start()
        cls.addClassCleanup(hashing.stop)
        cls.stub = StubNode()

    def with_answers(self, *changes: tuple[str, Any, Any]) -> Any:
        """Changes are a method, the block or the server it is asked about, or None for all, and
        what is answered instead: a value, or a function of the right answer."""

        def rpc(url: str, method: str, params: Optional[list[Any]] = None, timeout: int = 0) -> Any:
            answer = json.loads(json.dumps(self.stub.answer(method, params or [])))
            # The block is the first or the last parameter, never one in between.
            ends = (params[0], params[-1]) if params else ()
            blocks = [int(end, 16) for end in ends if isinstance(end, str) and len(end) < 20]
            for changed, where, new in changes:
                # A wrong answer about one block is the node's, never the reference's.
                here = where in (None, url) or (url == self.NODE and where in blocks)
                if changed == method and here:
                    answer = new(answer) if callable(new) else new
            return answer

        return unittest.mock.patch.object(sys.modules[__name__], "rpc_call", rpc)

    def gate(self, *changes: tuple[str, Any, Any], **options: Any) -> ValidationReport:
        accounts = canonical_accounts_for_network("hoodi")
        accounts[0]["storage_slots"] = [1_012 % 8191 + 8191]
        with (
            self.with_answers(*changes),
            unittest.mock.patch.object(
                sys.modules[__name__], "canonical_accounts_for_network", lambda _network: accounts
            ),
        ):
            return run_live_validation_gate(
                **{
                    "rpc_url": self.NODE,
                    "network": "hoodi",
                    "manifest": self.stub.manifest,
                    "durable_block": StubNode.DURABLE,
                    "live_tip": StubNode.TIP,
                    "stride": 4,
                    "history_profile": "all",
                    **options,
                }
            )

    def assert_fails(self, report: ValidationReport, reason: str) -> None:
        self.assertFalse(report.passed)
        self.assertTrue(report.failures)
        for failure in report.failures:
            self.assertRegex(failure, reason)

    def test_right_answers_pass_and_every_value_is_counted(self) -> None:
        flat, proofs = build_validation_heights(self.stub.manifest, StubNode.DURABLE, StubNode.TIP, 4)
        self.assertIn(self.AFTER_SEAM, flat)
        self.assertNotIn(self.AFTER_SEAM, proofs)
        for reference in (None, self.REFERENCE):
            report = self.gate(reference_rpc=reference)
            self.assertEqual((report.failures, report.passed), ([], True))
            self.assertIs(report.temporal_isolation_passed, True)
            # Two accounts, one with a slot, and the beacon root but at the genesis block.
            self.assertEqual(report.flat_state_checks, len(flat) * 7 + (len(flat) - 1) * 2)
            self.assertEqual(report.anchor_checks, 3)
            self.assertGreater(report.history_checks, 0)
            self.assertEqual(report.reference_matches > 0, reference is not None)

    def test_a_wrong_or_missing_value_next_to_a_seam_fails(self) -> None:
        where = f"^flat state block {self.AFTER_SEAM} "
        values = {
            "eth_getBalance": ("0x7", None, "", "0x", "7", 7, "wrong"),
            "eth_getTransactionCount": ("0x7", None, "0x"),
            "eth_getCode": ("0x6001", None, "0x600", "6000"),
        }
        right = self.gate().flat_state_checks
        for reference in (None, self.REFERENCE):
            for method, wrong in values.items():
                for value in wrong:
                    with self.subTest(reference=reference, method=method, value=value):
                        report = self.gate((method, self.AFTER_SEAM, value), reference_rpc=reference)
                        self.assert_fails(report, where)
                        self.assertEqual(len(report.failures), 2)
                        self.assertEqual(report.flat_state_checks, right - 7)
            for value in (word32_hex(7), None, "0x"):
                with self.subTest(reference=reference, storage=value):
                    report = self.gate(("eth_getStorageAt", self.AFTER_SEAM, value), reference_rpc=reference)
                    self.assert_fails(report, f"^(flat state )?block {self.AFTER_SEAM} ")

    def test_a_reference_that_does_not_answer_fails(self) -> None:
        report = self.gate(("eth_getBalance", self.REFERENCE, None), reference_rpc=self.REFERENCE)
        self.assert_fails(report, "expected a hex quantity, got None|^no (flat_state|proof)_checks passed$")

    def test_a_check_that_is_due_and_does_not_run_fails(self) -> None:
        without_root = {**self.stub.blocks[StubNode.DURABLE + 1]}
        del without_root["parentBeaconBlockRoot"]
        report = self.gate(("eth_getHeaderByNumber", StubNode.DURABLE + 1, without_root))
        self.assert_fails(report, "^temporal isolation failed at 10->11|^block 11 EIP-4788 check failed")
        self.assertIs(report.temporal_isolation_passed, False)
        self.assertEqual(len(report.failures), 2)

        manifest = {**self.stub.manifest, "chain_history_segments": []}
        for profile in ("all", "cl-window", "2epochs", "from-fork:cancun"):
            with self.subTest(profile=profile):
                report = self.gate(manifest=manifest, history_profile=profile)
                self.assert_fails(report, f"^history '{profile}' was requested, but no segment")
        self.assertTrue(self.gate(manifest=manifest, history_profile="none").passed)

        manifest = {**self.stub.manifest, "state_snapshots": [], "archive_segments": []}
        self.assert_fails(self.gate(manifest=manifest), "^no anchor_checks passed$")

    def test_isolation_is_not_claimed_where_it_cannot_be_checked(self) -> None:
        tip = StubNode.DURABLE
        report = self.gate(from_block=tip, live_tip=tip, history_profile="none")
        self.assertEqual((report.failures, report.passed), ([], True))
        self.assertIsNone(report.temporal_isolation_passed)
        # What is printed, logged and posted says so.
        said = isolation_outcome(dataclasses.asdict(report))
        self.assertEqual(said, "skipped (no block after 10)")
        self.assertEqual(isolation_outcome(dataclasses.asdict(self.gate())), "passed")
        forks = {**self.stub.manifest, "forks": {"cancun": 1_000}}
        with unittest.mock.patch.dict(NETWORK_CANCUN_BLOCK, {"hoodi": 1_000}):
            report = self.gate(manifest=forks, history_profile="none")
        self.assertIsNone(report.temporal_isolation_passed)
        self.assertEqual(report.temporal_isolation_skipped, "block 11 is before Cancun")

    def test_history_without_a_trace_fails(self) -> None:
        self.assert_fails(self.gate(("debug_traceBlockByNumber", None, None)), "debug_traceBlockByNumber: ")
        self.assert_fails(self.gate(("debug_traceBlockByNumber", None, [{}])), "debug_traceBlockByNumber: ")
        with self.with_answers():
            checks, failures = verify_chain_history_heights(self.NODE, [0], timeout=1, expected_oldest=0)
            self.assertGreater(checks, 0)
            self.assertEqual(len(failures), 1)
            self.assertRegex(failures[0], "^no block was traced")
            # Nothing is known of the state that the oldest block runs on.
            _, failures = verify_chain_history_heights(self.NODE, [6], timeout=1, oldest_state=6)
            self.assertRegex(failures[0], "^no block was traced")
            _, failures = verify_chain_history_heights(self.NODE, [6, 7], timeout=1, oldest_state=6)
            self.assertEqual(failures, [])

    def test_a_capability_that_is_missing_fails_although_history_starts_at_genesis(self) -> None:
        for name in ("blocks", "receipts", "logs", "tx"):
            for entry in (
                ...,
                None,
                {},
                {"disabled": False},
                {"oldestBlock": "0x0"},
                {"disabled": True, "oldestBlock": "0x0"},
                {"disabled": False, "oldestBlock": None},
                {"disabled": False, "oldestBlock": "0x1"},
            ):

                def change(capabilities: dict[str, Any]) -> dict[str, Any]:
                    del capabilities[name]
                    return capabilities if entry is ... else {**capabilities, name: entry}

                with self.subTest(name=name, entry=entry):
                    report = self.gate(("eth_capabilities", None, change))
                    self.assert_fails(report, rf"^eth_capabilities\.{name}: ")
        self.assert_fails(self.gate(("eth_capabilities", None, None)), r"^eth_capabilities\.")

    def test_history_that_is_not_what_the_headers_commit_to_fails(self) -> None:
        def other_topic(logs: list[dict[str, Any]]) -> list[dict[str, Any]]:
            logs[0]["topics"] = [word32_hex(7)]
            return logs

        def without_last_transaction(block: str) -> str:
            header, txs, ommers = rlp_decode(hex_to_bytes(block))
            return "0x" + rlp_encode([header, txs[:-1], ommers]).hex()

        raw = "0x" + self.stub.raw_blocks[1].hex()
        tip = StubNode.TIP
        # The filter of eth_getLogs, not a block, says where: every block has the wrong topic.
        logs = lambda answer: other_topic(answer) if answer else answer
        self.assert_fails(self.gate(("eth_getLogs", None, logs)), r"log\[0\]: eth_getLogs payload mismatch$")
        for answer, reason in (
            (without_last_transaction, "reconstructed transactionsRoot"),
            (raw, "the raw block is not block"),
            (None, "expected hex data, got 'None'"),
        ):
            with self.subTest(reason=reason):
                report = self.gate(("debug_getRawBlock", tip, answer))
                self.assert_fails(report, f"^history block {tip}: {reason}")

    def test_history_of_another_chain_fails_though_it_agrees_with_itself(self) -> None:
        # Block 4 of the same chain, served as the last one of a segment: every root is right.
        seam, other = StubNode.SEAM, StubNode.SEAM - 1

        def at_seam(method: str) -> tuple[str, int, Any]:
            return method, seam, self.stub.answer(method, [hex(other)])

        methods = ("eth_getBlockByNumber", "debug_getRawBlock", "eth_getBlockReceipts", "debug_getRawHeader")
        manifest = self.stub.manifest
        hashes = manifest_block_hashes(manifest["chain_history_segments"])
        self.assertEqual(sorted(hashes), [0, seam, seam + 1, StubNode.DURABLE])
        with self.with_answers(*map(at_seam, methods[:3])):
            _, failures = verify_chain_history_heights(self.NODE, [seam], timeout=1, expected_hashes=hashes)
        self.assertRegex(failures[0], rf"^history block {seam}: 0x[0-9a-f]{{64}} != manifest 0x")
        # Also of a segment whose blocks are not among the ones that are read whole.
        with self.with_answers(at_seam("debug_getRawHeader")):
            _, failures = verify_chain_history_heights(self.NODE, [2], timeout=1, expected_hashes=hashes)
        self.assertEqual(len(failures), 1)
        self.assertRegex(failures[0], rf"^history header {seam}: 0x[0-9a-f]{{64}} != manifest 0x")

        # A manifest that contradicts itself, or that lacks a hash, is not taken either.
        for change in ({"parent_hash": word32_hex(7)}, {"block_hash": None}):
            first, second = manifest["chain_history_segments"]
            changed = {**manifest, "chain_history_segments": [first, {**second, **change}]}
            report = self.gate(manifest=changed)
            self.assert_fails(report, "^history segments of the manifest: ValueError: ")

    def test_history_is_checked_against_the_raw_header(self) -> None:
        tip, wrong = StubNode.TIP, word32_hex(7)

        def with_root(block: dict[str, Any]) -> dict[str, Any]:
            return {**block, "receiptsRoot": wrong}

        report = self.gate(("eth_getBlockByNumber", tip, with_root))
        self.assert_fails(report, f"^history block {tip}: receiptsRoot {wrong} != raw header 0x")

        def with_hash(block: dict[str, Any]) -> dict[str, Any]:
            block["transactions"][1]["hash"] = wrong
            return block

        report = self.gate(("eth_getBlockByNumber", tip, with_hash))
        self.assert_fails(report, f"^history block {tip}: transaction 1 is 0x[0-9a-f]{{64}}, not {wrong}$")

        # Receipts that agree with what the block shows, but not with its header.
        def paid_more(receipts: list[dict[str, Any]]) -> list[dict[str, Any]]:
            receipts[0]["cumulativeGasUsed"] = "0x1"
            return receipts

        report = self.gate(("eth_getBlockReceipts", tip, paid_more))
        self.assert_fails(report, f"^history block {tip}: reconstructed receiptsRoot 0x")

    def test_pruned_history_is_refused_with_its_own_error_code(self) -> None:
        def checked(error: Any) -> list[str]:
            answers = self.with_answers()
            with answers:
                served = rpc_call

                def rpc(url: str, method: str, params: Any = None, timeout: int = 0) -> Any:
                    first = params[0].get("fromBlock") if method == "eth_getLogs" else (params or [""])[0]
                    if first == hex(StubNode.SEAM):
                        raise RpcError(method, error)
                    answer = served(url, method, params, timeout=timeout)
                    if method == "eth_capabilities":
                        answer = {name: {**entry, "oldestBlock": "0x6"} for name, entry in answer.items()}
                    return answer

                with unittest.mock.patch.object(sys.modules[__name__], "rpc_call", rpc):
                    return verify_chain_history_heights(self.NODE, [7], timeout=1, expected_oldest=6)[1]

        self.assertEqual(checked({"code": 4444, "message": "pruned"}), [])
        for error in (
            {"code": 44440, "message": "pruned"},
            {"code": "4444", "message": "pruned"},
            {"code": -32000, "message": "{'code': 4444}"},
            "{'code': 4444}",
        ):
            with self.subTest(error=error):
                failures = checked(error)
                self.assertEqual(len(failures), 3)
                for failure in failures:
                    self.assertRegex(failure, "^EIP-4444 boundary error mismatch")

    def test_archive_stats_must_show_the_blocks_expected(self) -> None:
        def stats(archived: str, edge: str = "disk edge block  10") -> str:
            return "\n".join(("INFO opened", "mode             sparse", archived, edge, "head block       12 (x)"))

        for archived, edge, from_block, expected in (
            ("archived blocks  0..=10", "disk edge block  10", 0, "0..=10"),
            ("archived blocks  5..=11", "disk edge block  11", 7, "5..=11"),
            ("archived blocks  none yet; serves from block 10", "disk edge block  10", 10, "10..=10"),
        ):
            self.assertEqual(check_archive_coverage(stats(archived, edge), from_block, 10), expected)
        for archived, edge in (
            ("archived blocks  1..=10", "disk edge block  10"),
            ("archived blocks  0..=9", "disk edge block  10"),
            ("archived blocks  0..=9", "disk edge block  9"),
            ("archived blocks  none yet; serves from block 0", "disk edge block  10"),
            ("archived blocks  none yet", "disk edge block  10"),
            ("archived blocks  0..=10", "disk edge block  none"),
            ("", "disk edge block  10"),
            ("archived blocks  0..=10\narchived blocks  0..=10", "disk edge block  10"),
        ):
            with self.subTest(archived=archived, edge=edge), self.assertRaises(ValueError):
                check_archive_coverage(stats(archived, edge), 0, 10)


class LoopTest(unittest.TestCase):
    """Whole runs of the script, with a script in place of ``ethrex``."""

    URL = "https://rpc.example.com/v3/0123456789abcdef-key"
    HASH = "0x" + "11" * 32

    def setUp(self) -> None:
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name).resolve()
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(self.root)
        (self.root / "jwt.hex").write_text("00")
        state = {"to_block": 5, "block_hash": self.HASH, "state_root": self.HASH}
        (self.root / "manifest.json").write_text(json.dumps({"state_snapshots": [state]}))
        self.script("exit 3")

    def script(self, *lines: str) -> None:
        script = self.root / "ethrex"
        started = self.root / "started"
        script.write_text("\n".join(["#!/bin/sh", f'(echo "$*"; env) >> {started}', *lines, ""]))
        script.chmod(0o755)

    def run_main(self, *flags: str, cycles: int = 1, **environ: str) -> tuple[int, str]:
        """``main`` until it returns, or fails for starting more than so many ``cycles``."""
        output = io.StringIO()
        wipe, wipes = DisposableDatadir.wipe, []

        def counted(disposable: DisposableDatadir) -> None:
            wipes.append(disposable)
            if len(wipes) > cycles:
                raise RuntimeError("the loop goes on")
            wipe(disposable)

        inherited = {
            name: value
            for name, value in os.environ.items()
            if name not in (RPC_VARIABLE, "ARCHIVE_DATADIR", "MULTISYNC_DATADIR")
            and not name.startswith("SLACK_")
        }
        with (
            unittest.mock.patch.dict(os.environ, {**inherited, **environ}, clear=True),
            unittest.mock.patch.object(DisposableDatadir, "wipe", counted),
            contextlib.redirect_stdout(output),
            contextlib.redirect_stderr(output),
        ):
            code = main(
                [
                    "--ethrex-bin", str(self.root / "ethrex"),
                    "--manifest-url", (self.root / "manifest.json").as_uri(),
                    "--telemetry-interval", "0",
                    "--min-free-gib", "0",
                    *flags,
                ]
            )
        return code, output.getvalue()

    def test_a_cycle_wipes_the_datadir_and_shows_no_secret(self) -> None:
        datadir = self.root / "el"
        datadir.mkdir()
        (datadir / MARKER_NAME).touch()
        (datadir / "old").touch()
        hook = "http://127.0.0.1:1/services/webhook-token"
        code, output = self.run_main(
            ARCHIVE_REFERENCE_RPC=self.URL,
            MULTISYNC_DATADIR="el",
            SLACK_WEBHOOK_URL_FAILED=hook,
            MAKEFLAGS=f" -- ARCHIVE_REFERENCE_RPC={self.URL}",
        )
        self.assertEqual(code, 1)
        self.assertIn("snapshot-sync failed with exit code 3", output)
        self.assertEqual(os.listdir(datadir), [MARKER_NAME])
        started = (self.root / "started").read_text()
        self.assertIn(f"archive snapshot-sync --manifest-url file://{self.root}", started)
        self.assertIn(f"--datadir {datadir} ", started)
        logs = [p.read_text() for p in (self.root / "archive_multisync_logs").rglob("*") if p.is_file()]
        self.assertGreater(len(logs), 1)
        for text in (output, started, *logs):
            self.assertNotIn("0123456789abcdef-key", text)
            self.assertNotIn("webhook-token", text)

    def test_the_live_command_does_not_hold_the_reference_rpc(self) -> None:
        with unittest.mock.patch.dict(os.environ, {RPC_VARIABLE: self.URL}):
            args = parse_args([])
        self.assertEqual(args.reference_rpc, self.URL)
        self.assertNotIn(self.URL, " ".join(build_live_ethrex_cmd(args)))
        self.assertNotIn(self.URL, " ".join(build_snapshot_sync_cmd(args)))

    def test_the_datadir_of_the_publisher_is_never_used(self) -> None:
        live = self.root / "live"
        live.mkdir()
        code, _ = self.run_main(ARCHIVE_DATADIR=str(live))
        self.assertEqual((code, os.listdir(live)), (1, []))
        default = self.root / "archive_multisync_data" / "el"
        self.assertEqual(os.listdir(default), [MARKER_NAME])
        command = (self.root / "started").read_text().splitlines()[0]
        self.assertIn(f"--datadir {default} ", command)

    def test_a_refused_wipe_ends_the_loop_before_anything_is_started(self) -> None:
        datadir = self.root / "el"
        datadir.mkdir()
        (datadir / "ethrexdb.dat").write_text("precious")
        code, output = self.run_main("--datadir", "el", "--continue-on-failure")
        self.assertEqual(code, 1)
        self.assertIn("refusing to wipe", output)
        self.assertEqual((datadir / "ethrexdb.dat").read_text(), "precious")

        (datadir / MARKER_NAME).touch()
        with (datadir / NODE_LOCK_NAME).open("w") as handle:
            fcntl.flock(handle, fcntl.LOCK_EX)
            code, output = self.run_main("--datadir", "el", "--continue-on-failure")
        self.assertEqual((code, output.count("FAILED")), (1, 1))
        self.assertIn("a running node holds", output)
        self.assertNotIn("the loop goes on", output)
        self.assertEqual((datadir / "ethrexdb.dat").read_text(), "precious")
        self.assertFalse((self.root / "started").exists())

    def test_a_node_is_left_running_only_if_the_loop_ends(self) -> None:
        # Restores at once, and never answers as a node.
        pid = self.root / "pid"
        self.script('[ "$2" = snapshot-sync ] && exit 0', f"echo $$ > {pid}", "exec sleep 60")
        flags = ("--catchup-timeout-min", "0", "--check-interval", "0", "--http-port", "1")
        nodes = []

        def stop(node: subprocess.Popen[Any], timeout_sec: int) -> None:
            node.kill()
            node.wait()
            nodes.append(node)

        with unittest.mock.patch.object(sys.modules[__name__], "stop_process_gracefully", stop):
            code, output = self.run_main(*flags, "--continue-on-failure")
            self.assertEqual((code, output.count("FAILED"), len(nodes)), (1, 1, 1))
            self.assertIn("catch-up to tip timed out", output)
            self.assertIn("the loop goes on", output)

            pid.unlink(missing_ok=True)
            code, output = self.run_main(*flags)
        self.assertEqual((code, output.count("FAILED"), len(nodes)), (1, 1, 1))
        deadline = time.monotonic() + 10
        while not (pid.is_file() and pid.read_text()) and time.monotonic() < deadline:
            time.sleep(0.01)
        os.kill(int(pid.read_text()), signal.SIGKILL)

    def test_a_cycle_fails_unless_archive_stats_shows_the_snapshot(self) -> None:
        self.script(
            '[ "$2" = snapshot-sync ] && exit 0',
            f'[ "$2" = stats ] && exec cat {self.root / "stats"}',
            "exec sleep 60",
        )
        blocks = iter(range(6, 1_000))
        header = {"hash": self.HASH, "stateRoot": self.HASH, "timestamp": hex(int(time.time()))}

        def rpc(_url: str, method: str, *_params: Any, **_options: Any) -> Any:
            return {
                "eth_blockNumber": lambda: hex(next(blocks)),
                "eth_syncing": lambda: False,
                "eth_getHeaderByNumber": lambda: header,
            }[method]()

        def stop(node: subprocess.Popen[Any], timeout_sec: int) -> int:
            node.kill()
            node.wait()
            return 0

        module = sys.modules[__name__]
        for archived, passes in (("0..=5", True), ("0..=4", False), ("1..=5", False)):
            (self.root / "stats").write_text(f"archived blocks  {archived}\ndisk edge block  5\n")
            with (
                self.subTest(archived=archived),
                unittest.mock.patch.object(module, "rpc_call", rpc),
                unittest.mock.patch.object(module, "stop_process_gracefully", stop),
                unittest.mock.patch.object(
                    module, "run_live_validation_gate", lambda **_options: ValidationReport(passed=True)
                ),
                unittest.mock.patch.object(
                    module, "verify_account_and_storage_proof", lambda **_options: (1, 0)
                ),
            ):
                code, output = self.run_main(
                    "--once", "--tip-soak-seconds", "0", "--check-interval", "0", "--http-port", "1"
                )
                self.assertEqual(code, 0 if passes else 1, output)
                self.assertEqual("archive stats failed: archive has blocks" in output, not passes)

    def test_errors_of_the_reference_rpc_do_not_show_its_url(self) -> None:
        header = {"hash": self.HASH, "stateRoot": self.HASH, "timestamp": "0x1"}
        answers = {"eth_blockNumber": "0x6", "eth_syncing": False, "eth_getHeaderByNumber": header}

        def rpc(answer: Any) -> Any:
            def read(request: Any, _limit: int, _timeout: float) -> bytes:
                url = request.full_url
                if url.startswith("file:"):
                    return (self.root / "manifest.json").read_bytes()
                if url == self.URL:
                    if isinstance(answer, Exception):
                        raise answer
                    return json.dumps(answer).encode()
                method = json.loads(request.data)["method"]
                return json.dumps({"result": answers.get(method)}).encode()

            return unittest.mock.patch.object(sys.modules[__name__], "read_answer", read)

        flags = ("--validate-only",)
        for answer in (
            {"result": None},
            {"error": {"message": f"quota of {self.URL} exceeded"}},
            ValueError(f"unknown url type: {self.URL!r}"),
            urllib.error.URLError(f"cannot reach {self.URL}"),
        ):
            with self.subTest(answer=answer), rpc(answer):
                code, output = self.run_main(*flags, ARCHIVE_REFERENCE_RPC=self.URL)
                self.assertEqual(code, 1)
                self.assertIn("reference RPC header 5: ", output)
                self.assertNotIn("0123456789abcdef-key", output)

        def broken(**_options: Any) -> None:
            raise RuntimeError(f"cannot reach {self.URL}")

        with (
            rpc({"result": None}),
            unittest.mock.patch.object(sys.modules[__name__], "run_live_validation_gate", broken),
        ):
            code, output = self.run_main(*flags, ARCHIVE_REFERENCE_RPC=self.URL)
        self.assertEqual(code, 1)
        self.assertIn("RuntimeError: cannot reach <redacted>", output)
        self.assertNotIn("0123456789abcdef-key", output)

    def test_command_line_errors_do_not_show_urls(self) -> None:
        for flags in (["--reference-rcp", self.URL], [f"--http-port={self.URL}"], ["--datadir", ""]):
            output = io.StringIO()
            with contextlib.redirect_stderr(output), self.assertRaises(SystemExit):
                parse_args(flags)
            self.assertIn("error: ", output.getvalue())
            self.assertNotIn("0123456789abcdef-key", output.getvalue())

    @NEEDS_MAKE
    def test_make_passes_the_rpc_on_without_showing_it(self) -> None:
        for target in ("run", "loop", "validate"):
            for as_option in (True, False):
                printed, arguments, found = make_with_reference_rpc(
                    f"archive-multisync-{target}", self.URL, as_option
                )
                self.assertIn("archive_snapshot_multisync.py", printed)
                self.assertIn("archive_snapshot_multisync.py", arguments)
                self.assertNotIn("0123456789abcdef-key", printed + arguments)
                self.assertEqual(found, self.URL)

    @NEEDS_MAKE
    def test_make_never_passes_the_datadir_of_the_publisher(self) -> None:
        with unittest.mock.patch.dict(os.environ, {"ARCHIVE_DATADIR": "/srv/live"}):
            _, arguments, _ = make_with_reference_rpc("archive-multisync-loop", "", False)
        self.assertIn("--datadir ./archive_multisync_data/el ", arguments)
        self.assertNotIn("/srv/live", arguments)


def run_self_test() -> int:
    suite = unittest.TestSuite()
    for case in (CryptoAndPlannerTest, HttpTest, DatadirTest, GateTest, LoopTest):
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(case))
    result = unittest.TextTestRunner(verbosity=1).run(suite)
    for test, reason in result.skipped:
        print(f"SKIPPED {test.id()}: {reason}", file=sys.stderr)
    print(f"SELF-TEST {'PASS' if result.wasSuccessful() else 'FAIL'}: {result.testsRun} tests")
    return 0 if result.wasSuccessful() else 1


# ---------------------------------------------------------------------------
# CLI Entrypoint
# ---------------------------------------------------------------------------

def parse_args(argv: Optional[list[str]] = None) -> argparse.Namespace:
    p = RedactingParser(
        description="Archive Snapshot Sync continuous loop runner & end-to-end validator"
    )
    p.add_argument("--self-test", action="store_true", help="Run the offline self-tests and exit")
    p.add_argument("--validate-only", action="store_true", help="Validate an already-running archive node without wiping or restarting it")

    p.add_argument("--ethrex-bin", default=os.environ.get("ETHREX_BIN", "ethrex"), help="Path to ethrex binary")
    p.add_argument("--network", default=os.environ.get("ARCHIVE_NETWORK", "mainnet"), help="Network name (mainnet, sepolia, hoodi)")
    p.add_argument("--datadir", default=os.environ.get("MULTISYNC_DATADIR") or "./archive_multisync_data/el", help=f"EL datadir, wiped at start of every loop cycle; has to be empty, new, or marked with a {MARKER_NAME} file (default: MULTISYNC_DATADIR)")
    p.add_argument("--manifest-url", default=os.environ.get("SNAPSHOT_MANIFEST_URL", ""), help="Snapshot manifest.json HTTP(S) or file:// URL")
    p.add_argument("--manifest-sha256", default=os.environ.get("SNAPSHOT_MANIFEST_SHA256", ""), help="Optional pinned SHA-256 of manifest.json")
    p.add_argument("--jwt-secret", default=os.environ.get("JWT_SECRET", "./jwt.hex"), help="Engine API JWT secret file")

    p.add_argument("--from-fork", default=None, help="Optional --from-fork passed to archive snapshot-sync")
    p.add_argument("--from-block", type=int, default=None, help="Optional --from-block passed to archive snapshot-sync")
    p.add_argument("--state-only", action="store_true", help="Pass --state-only to archive snapshot-sync")
    p.add_argument("--history", default="none", help="Chain history profile for v2 snapshot-sync (`none`, `cl-window`, `all`, `<N>epochs`, `from-fork:<fork>`)")
    p.add_argument("--concurrency", type=int, default=8, help="HTTP Range worker concurrency (default: 8)")
    p.add_argument("--chunk-mib", type=int, default=16, help="HTTP Range chunk size in MiB (default: 16)")
    p.add_argument("--archive-mode", default="sparse", choices=["sparse", "full"], help="Archive mode (default: sparse)")
    p.add_argument("--trie-stride", type=int, default=4096, help="Sparse archive trie stride (default: 4096)")

    p.add_argument("--http-addr", default="127.0.0.1")
    p.add_argument("--http-port", type=int, default=8545)
    p.add_argument("--rpc-host", default="127.0.0.1", help="Host used by validator to reach --http-port")
    p.add_argument("--authrpc-addr", default="127.0.0.1")
    p.add_argument("--authrpc-port", type=int, default=8551)
    p.add_argument("--p2p-port", type=int, default=30303)
    p.add_argument("--metrics-addr", default="127.0.0.1")
    p.add_argument("--metrics-port", type=int, default=9090, help="Prometheus metrics port (0 disables)")
    p.add_argument("--code-cache-size", type=int, default=536870912)
    p.add_argument("--rocksdb-block-cache-size", type=int, default=536870912)
    p.add_argument("--ethrexdb-cache-bytes", type=int, default=0, help="Optional ETHREXDB_CACHE_BYTES override")
    p.add_argument("--log-level", default="info")
    p.add_argument("--extra-ethrex-arg", dest="extra_ethrex_args", action="append", default=[], help="Extra flag passed to live ethrex (repeatable)")

    p.add_argument("--sync-timeout-min", type=int, default=120, help="Snapshot sync timeout in minutes (default: 120)")
    p.add_argument("--catchup-timeout-min", type=int, default=30, help="CL catch-up timeout in minutes (default: 30)")
    p.add_argument("--max-tip-age-sec", type=int, default=300, help="Max allowed head block timestamp age in seconds to consider tip reached (default: 300)")
    p.add_argument("--tip-soak-seconds", type=int, default=1800, help="Time to stay at live tip before validation (default: 1800 = 30m)")
    p.add_argument("--block-stall-timeout-sec", type=int, default=300, help="Fail if head does not advance for N seconds (default: 300)")
    p.add_argument("--check-interval", type=int, default=10, help="Polling interval in seconds (default: 10)")
    p.add_argument("--telemetry-interval", type=int, default=15, help="Telemetry sampling interval in seconds (default: 15)")
    p.add_argument("--min-free-gib", type=float, default=650.0, help="Fail-closed minimum free disk GiB before starting (default: 650)")

    p.add_argument("--reference-rpc", default=os.environ.get(RPC_VARIABLE) or None, help=f"Optional independent archive RPC URL for cross-checking headers & state (default: {RPC_VARIABLE}, which unlike this option does not show in the process list)")
    p.add_argument("--rpc-timeout", type=int, default=120, help="Per-call RPC timeout in seconds during validation")
    p.add_argument("--max-proof-heights", type=int, default=16, help="Maximum heights for EIP-1186 proof checks (default: 16)")
    p.add_argument("--offline-verify-sample", type=int, default=0, help="If >0, run `ethrex archive verify --state-only --sample N` during shutdown gate")

    p.add_argument("--logs-dir", default="./archive_multisync_logs", help="Directory for run logs & run_history.log")
    p.add_argument("--once", action="store_true", help="Run a single full cycle and exit instead of looping")
    p.add_argument("--continue-on-failure", action="store_true", help="Continue looping even after a failed run (default: stop and preserve DB)")
    p.add_argument("--no-slack", action="store_true", help="Disable Slack webhook notifications")
    args = p.parse_args(argv)
    if not args.datadir:
        p.error("--datadir must not be empty")
    # What is checked before a wipe and what ethrex gets must be the same directory.
    args.datadir = os.path.abspath(args.datadir)
    return args


def main(argv: Optional[list[str]] = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()
    try:
        return run(args)
    except KeyboardInterrupt:
        print("\nInterrupted by user", file=sys.stderr)
        return 130
    except WipeRefused as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1
    except Exception:
        # Errors can quote the URL of the reference RPC, which can hold a key.
        print(redact(traceback.format_exc(), url_secrets(args.reference_rpc)), file=sys.stderr)
        return 1


def run(args: argparse.Namespace) -> int:
    if not args.manifest_url:
        print("Error: --manifest-url (or SNAPSHOT_MANIFEST_URL) is required", file=sys.stderr)
        return 2

    if args.validate_only:
        manifest = http_get_json(args.manifest_url, timeout=30)
        durable_block = max(int(s["to_block"]) for s in manifest.get("state_snapshots", []))
        rpc_url = f"http://{args.rpc_host}:{args.http_port}"
        live_tip = hex_to_int(rpc_call(rpc_url, "eth_blockNumber", timeout=15))
        syncing = rpc_call(rpc_url, "eth_syncing", timeout=15)
        if syncing is not False:
            print(f"FAIL: node at {rpc_url} reports eth_syncing={syncing}", file=sys.stderr)
            return 1
        effective_from = 0
        if args.state_only:
            effective_from = durable_block
        elif args.from_block is not None:
            effective_from = args.from_block
        elif args.from_fork:
            effective_from = int(manifest.get("forks", {}).get(args.from_fork.lower(), 0))
        rep = run_live_validation_gate(
            rpc_url=rpc_url,
            network=args.network,
            manifest=manifest,
            durable_block=durable_block,
            live_tip=live_tip,
            stride=args.trie_stride,
            from_block=effective_from,
            reference_rpc=args.reference_rpc,
            rpc_timeout=args.rpc_timeout,
            max_proof_heights=args.max_proof_heights,
            history_profile=args.history,
        )
        print(json.dumps(dataclasses.asdict(rep), indent=2))
        return 0 if rep.passed else 1

    with DisposableDatadir(args.datadir) as disposable:
        return run_loop(args, disposable)


def run_loop(args: argparse.Namespace, disposable: DisposableDatadir) -> int:
    logs_dir = Path(args.logs_dir)
    logs_dir.mkdir(parents=True, exist_ok=True)
    run_count = next_run_count(logs_dir)

    while True:
        run_id = datetime.now(timezone.utc).strftime("%Y%m%d_%H%M%S")
        summary = run_single_cycle(args, disposable, run_count, run_id)
        append_run_history(logs_dir, summary)

        if not args.no_slack:
            ok = summary["status"] == "success"
            webhook = os.environ.get("SLACK_WEBHOOK_URL_SUCCESS" if ok else "SLACK_WEBHOOK_URL_FAILED")
            t = summary.get("timings_sec", {})
            v = summary.get("validation") or {}
            icon = "✅" if ok else "❌"
            send_slack(
                webhook,
                f"{icon} Archive Snapshot Multisync Run #{run_count} ({args.network})",
                [
                    ("Host", f"`{summary['hostname']}`"),
                    ("Binary", f"`{Path(args.ethrex_bin).name}`"),
                    ("Run ID", f"`{run_id}`"),
                    ("Snapshot Sync", f"`{fmt_duration(t.get('snapshot_sync', 0))}`"),
                    ("Catch-up / Total to Tip", f"`{fmt_duration(t.get('catchup', 0))}` / `{fmt_duration(t.get('total_to_tip', 0))}`"),
                    ("Tip Soak", f"`{fmt_duration(t.get('tip_soak', 0))}` (+{summary.get('blocks', {}).get('soak_blocks_advanced', 0)} blocks to `#{summary.get('blocks', {}).get('post_soak_block', '-')}`)"),
                    ("EL Disk / Peak RSS", f"`{summary.get('telemetry', {}).get('el_disk_gib', 0)} GiB` / `{summary.get('telemetry', {}).get('max_rss_mib', 0)} MiB`"),
                    ("End-to-End Validation", f"`anchors={v.get('anchor_checks', 0)} flat={v.get('flat_state_checks', 0)} proofs={v.get('proof_checks', 0)} isolation={isolation_outcome(v)} restart={v.get('restart_recovery_sec')}s post_restart={v.get('post_restart_checks', 0)}`"),
                    ("Logs", f"`{logs_dir / ('run_' + run_id)}`"),
                    ("Result", f"`{summary['status'].upper()}`" + (f" — {summary['error']}" if summary.get("error") else "")),
                ],
            )

        if summary["status"] == "success":
            print(f"[{utc_now_iso()}] Run #{run_count} COMPLETE — PASS", flush=True)
            if args.once:
                return 0
            run_count += 1
        else:
            print(
                f"[{utc_now_iso()}] Run #{run_count} FAILED: {summary['error']}\n"
                f"Datadir preserved for inspection: {args.datadir}\n"
                f"Run logs: {logs_dir / ('run_' + run_id)}",
                file=sys.stderr,
                flush=True,
            )
            if summary.get("fatal") or not args.continue_on_failure:
                return 1
            run_count += 1


if __name__ == "__main__":
    sys.exit(main())

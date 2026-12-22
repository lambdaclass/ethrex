#!/usr/bin/env python3
"""Continuous Archive Snapshot Sync loop runner & end-to-end validator for ethrex.

Mirrors the operational workflow of ``tooling/sync/docker_monitor.py`` (multisync),
adapted for bare-metal or containerized ``ethrex archive snapshot-sync`` nodes:

  1. Wipe the EL datadir cleanly (starting from zero).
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
         segment seams, durable snapshot cut, first live block, and tip.
       - Independent pure-Python Keccak-256 + RLP + MPT cryptographic
         verification of EIP-1186 ``eth_getProof`` account & storage proofs
         plus ``keccak256(code) == codeHash``.
       - Negative temporal-isolation check (EIP-4788 beacon roots slot value
         at block B vs B+1) proving historical state does not bleed into tip.
       - Graceful ``SIGINT`` shutdown, ``ethrex archive stats`` coverage check,
         optional offline ``ethrex archive verify``, fast restart recovery, and
         post-restart historical + live proof verification.
  6. Persist logs, JSON summary, append-only ``run_history.log``, and optional
     Slack notifications. On failure, preserve the datadir for post-mortem
     inspection and exit non-zero; on success, loop cleanly (unless ``--once``).
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Optional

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
    req = urllib.request.Request(url, headers={"User-Agent": "ethrex-archive-multisync/1.0"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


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
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        body = json.loads(resp.read().decode("utf-8"))
    if "error" in body and body["error"] is not None:
        raise RuntimeError(f"RPC {method}({params}) error: {body['error']}")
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
        raise RuntimeError(f"missing header for block {block_num} on {url}")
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
    temporal_isolation_passed: bool = False
    restart_recovery_sec: Optional[float] = None
    post_restart_checks: int = 0
    archive_stats_summary: str = ""
    failures: list[str] = field(default_factory=list)
    timings_sec: dict[str, float] = field(default_factory=dict)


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
    if not segs or prof in ("", "none", "off"):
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


def verify_chain_history_heights(
    rpc_url: str,
    heights: list[int],
    timeout: int,
    expected_oldest: Optional[int] = None,
) -> tuple[int, list[str]]:
    """Independently verify block bodies, receipts MPT roots, logs blooms, tx lookups,
    eth_getLogs parity, debug_traceBlockByNumber, eth_capabilities, and EIP-4444
    boundary refusal (`4444`) below `expected_oldest`."""
    checks = 0
    failures: list[str] = []
    traced_one = False

    # Verify eth_capabilities reports active history matching expected_oldest.
    try:
        caps = rpc_call(rpc_url, "eth_capabilities", [], timeout=timeout)
        for field_name in ("blocks", "receipts", "logs", "tx"):
            entry = caps.get(field_name, {})
            if entry.get("disabled") is True:
                failures.append(f"eth_capabilities.{field_name} is disabled when history was requested")
            elif expected_oldest is not None:
                got_oldest = hex_to_int(entry.get("oldestBlock", "0x0"))
                if got_oldest != expected_oldest:
                    failures.append(
                        f"eth_capabilities.{field_name}.oldestBlock={got_oldest} != expected {expected_oldest}"
                    )
        checks += 1
    except Exception as exc:
        failures.append(f"eth_capabilities check failed: {exc}")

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
            except RuntimeError as exc:
                if "'code': 4444" not in str(exc) and '"code": 4444' not in str(exc):
                    failures.append(
                        f"EIP-4444 boundary error mismatch for {method}({pruned_blk}): {exc}"
                    )
                else:
                    checks += 1

    for blk in heights:
        bhex = hex(blk)
        try:
            block = rpc_call(rpc_url, "eth_getBlockByNumber", [bhex, True], timeout=timeout)
            if not block:
                failures.append(f"history block {blk}: eth_getBlockByNumber returned null")
                continue
            txs = block.get("transactions", [])
            receipts = rpc_call(rpc_url, "eth_getBlockReceipts", [bhex], timeout=timeout)
            if receipts is None or len(receipts) != len(txs):
                failures.append(
                    f"history block {blk}: receipts len {None if receipts is None else len(receipts)} != txs len {len(txs)}"
                )
                continue

            # Reconstruct consensus receiptsRoot and aggregate 2048-bit logsBloom independently.
            encoded_rcpts = [encode_rpc_receipt_consensus(r) for r in receipts]
            got_rcpt_root = compute_ordered_trie_root(encoded_rcpts)
            exp_rcpt_root = hex_to_bytes(block["receiptsRoot"])
            if got_rcpt_root != exp_rcpt_root:
                failures.append(
                    f"history block {blk}: reconstructed receiptsRoot 0x{got_rcpt_root.hex()} != header {block['receiptsRoot']}"
                )
            all_logs = [log for r in receipts for log in r.get("logs", [])]
            got_bloom = compute_logs_bloom(all_logs)
            exp_bloom = hex_to_bytes(block["logsBloom"])
            if got_bloom != exp_bloom:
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
                    if gl["address"].lower() != el["address"].lower() or gl["data"].lower() != el["data"].lower():
                        failures.append(f"history block {blk} log[{li}]: eth_getLogs payload mismatch")
                        break
            checks += 1

            # Verify debug_traceBlockByNumber on one non-empty historical block (proves state + body join!).
            if not traced_one and 0 < len(txs) <= 250 and blk > 0:
                traces = rpc_call(
                    rpc_url,
                    "debug_traceBlockByNumber",
                    [bhex, {"tracer": "callTracer"}],
                    timeout=timeout,
                )
                if not isinstance(traces, list) or len(traces) != len(txs):
                    failures.append(
                        f"history block {blk}: debug_traceBlockByNumber returned {type(traces).__name__} len != {len(txs)}"
                    )
                else:
                    checks += 1
                    traced_one = True
        except Exception as exc:
            failures.append(f"history validation block {blk}: {exc}")

    return checks, failures


def verify_account_and_storage_proof(
    rpc_url: str,
    block_num: int,
    header: dict[str, Any],
    address: str,
    storage_slots: list[int],
    timeout: int = 120,
    reference_rpc: Optional[str] = None,
) -> tuple[int, int]:
    """Run ``eth_getProof`` + ``eth_getBalance`` + ``eth_getCode`` and independently
    verify the MPT account proof, storage proofs, and bytecode Keccak hash against
    ``header['stateRoot']``. Returns ``(proof_checks, ref_matches)``."""
    bhex = hex(block_num)
    slot_hexes = [word32_hex(s) for s in storage_slots]
    proof = rpc_call(rpc_url, "eth_getProof", [address, slot_hexes, bhex], timeout=timeout)
    bal = rpc_call(rpc_url, "eth_getBalance", [address, bhex], timeout=timeout)
    nonce_rpc = rpc_call(rpc_url, "eth_getTransactionCount", [address, bhex], timeout=timeout)
    code_hex = rpc_call(rpc_url, "eth_getCode", [address, bhex], timeout=timeout)
    code_bytes = hex_to_bytes(code_hex)

    state_root = hex_to_bytes(header["stateRoot"])
    acct_key_hash = keccak256(hex_to_bytes(address))
    acct_rlp = verify_mpt_proof(state_root, acct_key_hash, proof["accountProof"])

    proof_balance = hex_to_int(proof["balance"])
    proof_nonce = hex_to_int(proof["nonce"])
    proof_storage_hash = hex_to_bytes(proof["storageHash"])
    proof_code_hash = hex_to_bytes(proof["codeHash"])

    if proof_balance != hex_to_int(bal):
        raise ValueError(
            f"block {block_num} {address}: balance mismatch proof={proof_balance} rpc={hex_to_int(bal)}"
        )
    if proof_nonce != hex_to_int(nonce_rpc):
        raise ValueError(
            f"block {block_num} {address}: nonce mismatch proof={proof_nonce} rpc={hex_to_int(nonce_rpc)}"
        )

    if acct_rlp is None:
        # Cryptographically proven account absence
        if proof_balance != 0 or proof_nonce != 0 or code_bytes != b"":
            raise ValueError(
                f"block {block_num} {address}: exclusion proof returned for non-empty account"
            )
        if proof_code_hash not in (EMPTY_CODE_HASH, b"\x00" * 32):
            raise ValueError(
                f"block {block_num} {address}: unexpected codeHash on absent account"
            )
        storage_root = EMPTY_TRIE_ROOT
    else:
        decoded = rlp_decode(acct_rlp)
        if not isinstance(decoded, list) or len(decoded) != 4:
            raise ValueError(f"block {block_num} {address}: invalid RLP account tuple")
        d_nonce, d_bal, d_sroot, d_chash = decoded
        if int.from_bytes(d_nonce, "big") != proof_nonce:
            raise ValueError(f"block {block_num} {address}: MPT nonce != proof nonce")
        if int.from_bytes(d_bal, "big") != proof_balance:
            raise ValueError(f"block {block_num} {address}: MPT balance != proof balance")
        if d_sroot != proof_storage_hash:
            raise ValueError(f"block {block_num} {address}: MPT storageRoot != proof storageHash")
        if d_chash != proof_code_hash:
            raise ValueError(f"block {block_num} {address}: MPT codeHash != proof codeHash")
        actual_code_hash = keccak256(code_bytes)
        if actual_code_hash != d_chash:
            raise ValueError(
                f"block {block_num} {address}: keccak256(eth_getCode)={actual_code_hash.hex()} "
                f"!= MPT codeHash={d_chash.hex()}"
            )
        storage_root = d_sroot

    checks = 1
    for idx, slot in enumerate(storage_slots):
        sp = proof["storageProof"][idx]
        if hex_to_int(sp["key"]) != slot:
            raise ValueError(f"block {block_num} {address}: storageProof key mismatch")
        val_rlp = verify_mpt_proof(storage_root, keccak256(slot.to_bytes(32, "big")), sp["proof"])
        proven_val = 0 if val_rlp is None else int.from_bytes(rlp_decode(val_rlp), "big")
        reported_val = hex_to_int(sp["value"])
        rpc_stor = hex_to_int(rpc_call(rpc_url, "eth_getStorageAt", [address, word32_hex(slot), bhex], timeout=timeout))
        if proven_val != reported_val or proven_val != rpc_stor:
            raise ValueError(
                f"block {block_num} {address} slot {slot}: proven={proven_val} "
                f"proof_val={reported_val} rpc={rpc_stor}"
            )
        checks += 1

    ref_matches = 0
    if reference_rpc:
        ref_bal = rpc_call(reference_rpc, "eth_getBalance", [address, bhex], timeout=timeout)
        ref_nonce = rpc_call(reference_rpc, "eth_getTransactionCount", [address, bhex], timeout=timeout)
        if hex_to_int(ref_bal) != proof_balance or hex_to_int(ref_nonce) != proof_nonce:
            raise ValueError(
                f"block {block_num} {address}: mismatch vs reference RPC "
                f"(local bal={proof_balance} nonce={proof_nonce}, ref bal={ref_bal} nonce={ref_nonce})"
            )
        ref_matches += 1

    return checks, ref_matches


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
            h_ref = fetch_header_via_rpc(reference_rpc, b, timeout=rpc_timeout)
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
    cancun_block = NETWORK_CANCUN_BLOCK.get(network.lower(), 0)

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
            addr = acct["address"]
            try:
                _ = rpc_call(rpc_url, "eth_getBalance", [addr, bhex], timeout=rpc_timeout)
                _ = rpc_call(rpc_url, "eth_getTransactionCount", [addr, bhex], timeout=rpc_timeout)
                code = rpc_call(rpc_url, "eth_getCode", [addr, bhex], timeout=rpc_timeout)
                min_code_blk = acct.get("min_code_block")
                if min_code_blk is not None and blk >= min_code_blk and len(hex_to_bytes(code)) == 0:
                    rep.failures.append(f"block {blk} {acct['label']}: expected non-empty contract code")
                rep.flat_state_checks += 3
                for slot in acct["storage_slots"]:
                    _ = rpc_call(rpc_url, "eth_getStorageAt", [addr, word32_hex(slot), bhex], timeout=rpc_timeout)
                    rep.flat_state_checks += 1
            except Exception as exc:
                rep.failures.append(f"flat state block {blk} {acct['label']}: {exc}")

        # EIP-4788 live beacon roots eth_call + storage check post-Cancun
        if blk >= cancun_block and hdr.get("parentBeaconBlockRoot"):
            try:
                ts = hex_to_int(hdr["timestamp"])
                slot = (ts % 8191) + 8191
                expected = hex_to_bytes(hdr["parentBeaconBlockRoot"])
                stor = hex_to_bytes(rpc_call(rpc_url, "eth_getStorageAt", [MAINNET_BEACON_ROOTS, hex(slot), bhex], timeout=rpc_timeout))
                call_out = hex_to_bytes(rpc_call(rpc_url, "eth_call", [{"to": MAINNET_BEACON_ROOTS, "data": word32_hex(ts)}, bhex], timeout=rpc_timeout))
                if stor != expected:
                    rep.failures.append(f"block {blk} EIP-4788 storage != parentBeaconBlockRoot")
                if call_out != expected:
                    rep.failures.append(f"block {blk} EIP-4788 eth_call != parentBeaconBlockRoot")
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
            if blk >= cancun_block and hdr.get("parentBeaconBlockRoot"):
                ts = hex_to_int(hdr["timestamp"])
                slot = (ts % 8191) + 8191
                proof_targets.append((MAINNET_BEACON_ROOTS, [slot]))
            elif blk >= 11_184_524:
                proof_targets.append((MAINNET_DEPOSIT, [0]))
            else:
                proof_targets.append((MAINNET_EF, []))
        else:
            if blk >= cancun_block and hdr.get("parentBeaconBlockRoot"):
                ts = hex_to_int(hdr["timestamp"])
                slot = (ts % 8191) + 8191
                proof_targets.append((MAINNET_BEACON_ROOTS, [slot]))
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
    if iso_base >= cancun_block and iso_base + 1 <= live_tip:
        try:
            hdr_next = fetch_header_via_rpc(rpc_url, iso_base + 1, timeout=rpc_timeout)
            if hdr_next.get("parentBeaconBlockRoot"):
                ts_next = hex_to_int(hdr_next["timestamp"])
                slot_next = (ts_next % 8191) + 8191
                v_prev = rpc_call(rpc_url, "eth_getStorageAt", [MAINNET_BEACON_ROOTS, hex(slot_next), hex(iso_base)], timeout=rpc_timeout)
                v_next = rpc_call(rpc_url, "eth_getStorageAt", [MAINNET_BEACON_ROOTS, hex(slot_next), hex(iso_base + 1)], timeout=rpc_timeout)
                expected_next = hex_to_bytes(hdr_next["parentBeaconBlockRoot"])
                if v_prev.lower() == v_next.lower():
                    rep.failures.append(
                        f"temporal isolation failed at {iso_base}->{iso_base+1}: slot {slot_next} identical ({v_prev})"
                    )
                elif hex_to_bytes(v_next) != expected_next:
                    rep.failures.append(
                        f"temporal isolation value mismatch at {iso_base+1}: {v_next} != {hdr_next['parentBeaconBlockRoot']}"
                    )
                else:
                    rep.temporal_isolation_passed = True
        except Exception as exc:
            rep.failures.append(f"temporal isolation check failed: {exc}")
    else:
        rep.temporal_isolation_passed = True
    rep.timings_sec["temporal_isolation"] = round(time.monotonic() - t3, 3)

    # 5. Chain History cryptographic validation (when history was requested/mounted)
    selected_history_segs = resolve_expected_history_segments(manifest, durable_block, history_profile)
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
        hc, hfail = verify_chain_history_heights(
            rpc_url,
            hist_heights,
            timeout=rpc_timeout,
            expected_oldest=expected_oldest,
        )
        rep.history_checks += hc
        rep.failures.extend(hfail)
        rep.timings_sec["chain_history"] = round(time.monotonic() - t4, 3)

    rep.timings_sec["total_live_validation"] = round(time.monotonic() - t_total, 3)
    rep.passed = len(rep.failures) == 0
    return rep


# ---------------------------------------------------------------------------
# Managed Node Lifecycle & Loop Runner
# ---------------------------------------------------------------------------

def safe_wipe_datadir(datadir: Path) -> None:
    """Fail-closed wipe of an EL datadir (refuses root, home, or shallow system paths)."""
    resolved = datadir.resolve()
    home = Path.home().resolve()
    if resolved in (Path("/"), home) or len(resolved.parts) < 3:
        raise ValueError(f"refusing to wipe unsafe datadir path: {resolved}")
    if resolved.exists():
        shutil.rmtree(resolved)
    resolved.mkdir(parents=True, exist_ok=True)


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


def run_single_cycle(args: argparse.Namespace, run_count: int, run_id: str) -> dict[str, Any]:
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
    safe_wipe_datadir(datadir)
    avail_gib = free_disk_gib(datadir)
    if avail_gib < args.min_free_gib:
        summary["error"] = f"insufficient disk space: {avail_gib:.1f} GiB free < {args.min_free_gib:.1f} GiB required"
        return summary

    # ------------------------------------------------------------------
    # Stage 1: Snapshot Sync from zero
    # ------------------------------------------------------------------
    print(f"[{utc_now_iso()}] Run #{run_count} ({run_id}) Stage 1/4: archive snapshot-sync from zero -> #{durable_block}", flush=True)
    snap_cmd = [
        str(ethrex_bin),
        "archive",
        "snapshot-sync",
        "--manifest-url", args.manifest_url,
        "--network", args.network,
        "--datadir", str(datadir),
        "--storage-backend", "ethrexdb",
        "--archive",
        "--archive.mode", args.archive_mode,
        "--archive.trie-stride", str(args.trie_stride),
        "--concurrency", str(args.concurrency),
        "--chunk-mib", str(args.chunk_mib),
    ]
    if args.manifest_sha256:
        snap_cmd += ["--manifest-sha256", args.manifest_sha256]
    if args.from_fork:
        snap_cmd += ["--from-fork", args.from_fork]
    elif args.from_block is not None:
        snap_cmd += ["--from-block", str(args.from_block)]
    if args.state_only:
        snap_cmd += ["--state-only"]
    if getattr(args, "history", "none").lower() not in ("none", "off", ""):
        snap_cmd += ["--history", args.history]

    t_snap_start = time.monotonic()
    snap_log = run_dir / "snapshot_sync.log"
    with snap_log.open("w", encoding="utf-8") as lf:
        snap_proc = subprocess.Popen(snap_cmd, stdout=lf, stderr=subprocess.STDOUT)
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
    live_env = os.environ.copy()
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
            ).decode(errors="replace")
            (run_dir / "archive_stats.txt").write_text(stats_out, encoding="utf-8")
            val.archive_stats_summary = " | ".join(
                line.strip() for line in stats_out.splitlines() if line.strip()
            )[:400]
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
            f"proofs={val.proof_checks} iso={val.temporal_isolation_passed} "
            f"restart={val.restart_recovery_sec}s post_restart={val.post_restart_checks}",
            flush=True,
        )
        return summary
    finally:
        if not keep_running_on_error and live_proc.poll() is None:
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
# Built-in Cryptographic & Planner Self-Tests
# ---------------------------------------------------------------------------

def run_self_test() -> None:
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
    print("SELF-TEST PASS: Keccak-256, RLP, MPT inclusion/exclusion/tamper, height planner OK")


# ---------------------------------------------------------------------------
# CLI Entrypoint
# ---------------------------------------------------------------------------

def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="Archive Snapshot Sync continuous loop runner & end-to-end validator"
    )
    p.add_argument("--self-test", action="store_true", help="Run built-in crypto & planner self-tests and exit")
    p.add_argument("--validate-only", action="store_true", help="Validate an already-running archive node without wiping or restarting it")

    p.add_argument("--ethrex-bin", default=os.environ.get("ETHREX_BIN", "ethrex"), help="Path to ethrex binary")
    p.add_argument("--network", default=os.environ.get("ARCHIVE_NETWORK", "mainnet"), help="Network name (mainnet, sepolia, hoodi)")
    p.add_argument("--datadir", default=os.environ.get("ARCHIVE_DATADIR", "./archive_multisync_data/el"), help="EL datadir (wiped at start of every loop cycle)")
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

    p.add_argument("--reference-rpc", default=None, help="Optional independent archive RPC URL for cross-checking headers & state")
    p.add_argument("--rpc-timeout", type=int, default=120, help="Per-call RPC timeout in seconds during validation")
    p.add_argument("--max-proof-heights", type=int, default=16, help="Maximum heights for EIP-1186 proof checks (default: 16)")
    p.add_argument("--offline-verify-sample", type=int, default=0, help="If >0, run `ethrex archive verify --state-only --sample N` during shutdown gate")

    p.add_argument("--logs-dir", default="./archive_multisync_logs", help="Directory for run logs & run_history.log")
    p.add_argument("--once", action="store_true", help="Run a single full cycle and exit instead of looping")
    p.add_argument("--continue-on-failure", action="store_true", help="Continue looping even after a failed run (default: stop and preserve DB)")
    p.add_argument("--no-slack", action="store_true", help="Disable Slack webhook notifications")
    return p.parse_args()


def main() -> int:
    args = parse_args()
    if args.self_test:
        run_self_test()
        return 0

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

    logs_dir = Path(args.logs_dir)
    logs_dir.mkdir(parents=True, exist_ok=True)
    run_count = next_run_count(logs_dir)

    try:
        while True:
            run_id = datetime.now(timezone.utc).strftime("%Y%m%d_%H%M%S")
            summary = run_single_cycle(args, run_count, run_id)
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
                        ("End-to-End Validation", f"`anchors={v.get('anchor_checks', 0)} flat={v.get('flat_state_checks', 0)} proofs={v.get('proof_checks', 0)} iso={v.get('temporal_isolation_passed')} restart={v.get('restart_recovery_sec')}s post_restart={v.get('post_restart_checks', 0)}`"),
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
                if not args.continue_on_failure:
                    return 1
                run_count += 1
    except KeyboardInterrupt:
        print("\nInterrupted by user", file=sys.stderr)
        return 130


if __name__ == "__main__":
    sys.exit(main())

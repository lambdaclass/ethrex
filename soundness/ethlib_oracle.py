#!/usr/bin/env python3
"""Four-way cross-check against EthLib's Lean 4 `eth_keccak_f1600` export and EIPs#12961 vectors."""

from __future__ import annotations

import hashlib
import os
import struct
import subprocess
import sys

SINGLE_BIT_CORPUS_SHA256 = "6c4ee9156a3ea2d89634415e047340f0df5141acb662c5fd62ba29da54149260"

MASK64 = (1 << 64) - 1
ROUND_CONSTANTS = (
    0x0000000000000001, 0x0000000000008082, 0x800000000000808A, 0x8000000080008000,
    0x000000000000808B, 0x0000000080000001, 0x8000000080008081, 0x8000000000008009,
    0x000000000000008A, 0x0000000000000088, 0x0000000080008009, 0x000000008000000A,
    0x000000008000808B, 0x800000000000008B, 0x8000000000008089, 0x8000000000008003,
    0x8000000000008002, 0x8000000000000080, 0x000000000000800A, 0x800000008000000A,
    0x8000000080008081, 0x8000000000008080, 0x0000000080000001, 0x8000000080008008,
)
ROTATION_OFFSETS = (
    (0, 36, 3, 41, 18),
    (1, 44, 10, 45, 2),
    (62, 6, 43, 15, 61),
    (28, 55, 25, 21, 56),
    (27, 20, 39, 8, 14),
)

CASE1_OUT = bytes.fromhex(
    "e7dde140798f25f18a47c033f9ccd584eea95aa61e2698d54d49806f304715bd"
    "57d05362054e288bd46f8e7f2da497ffc44746a4a0e5fe90762e19d60cda5b8c"
    "9c05191bf7a630ad64fc8fd0b75a933035d617233fa95aeb0321710d26e6a6a9"
    "5f55cfdb167ca58126c84703cd31b8439f56a5111a2ff20161aed9215a63e505"
    "f270c98cf2febe641166c47b95703661cb0ed04f555a7cb8c832cf1c8ae83e8c"
    "14263aae22790c94e409c5a224f94118c26504e72635f5163ba1307fe944f675"
    "49a2ec5c7bfff1ea"
)
CASE4_OUT = bytes.fromhex(
    "3ccb6ef94d955c2d6db55770d02c336a6c6bd770128d3d0994d06955b2d9208a"
    "56f1e7e5994f9c4f38fb65daa2b957f90daf7512ae3d7785f710d8c347f2f4fa"
    "59879af7e69e1b1f25b498ee0fccfee4a168ceb9b661ce684f978fbac466eade"
    "f5b1af6e833dc433d9db1927045406e065128309f0a9f87c434717bfa64954fd"
    "404b99d833addd9774e70b5dfcd5ea483cb0b755eec8b8e3e9429e646e22a091"
    "7bddbae729310e90e8cca3fac59e2a20b63d1c4e4602345b59104ca4624e9f60"
    "5cbf8f6ad26cd020"
)


def rotl64(x: int, n: int) -> int:
    return x if n == 0 else ((x << n) | (x >> (64 - n))) & MASK64


def py_keccak_f1600(state: bytes) -> bytes:
    lanes = struct.unpack("<25Q", state)
    a = [[lanes[x + 5 * y] for y in range(5)] for x in range(5)]
    for rc in ROUND_CONSTANTS:
        c = [a[x][0] ^ a[x][1] ^ a[x][2] ^ a[x][3] ^ a[x][4] for x in range(5)]
        d = [c[(x - 1) % 5] ^ rotl64(c[(x + 1) % 5], 1) for x in range(5)]
        for x in range(5):
            for y in range(5):
                a[x][y] ^= d[x]
        b = [[0] * 5 for _ in range(5)]
        for x in range(5):
            for y in range(5):
                b[y][(2 * x + 3 * y) % 5] = rotl64(a[x][y], ROTATION_OFFSETS[x][y])
        for x in range(5):
            for y in range(5):
                a[x][y] = b[x][y] ^ ((~b[(x + 1) % 5][y] & MASK64) & b[(x + 2) % 5][y])
        a[0][0] ^= rc
    return struct.pack("<25Q", *(a[x][y] for y in range(5) for x in range(5)))


def fail(msg: str) -> None:
    print(f"ETHLIB_ORACLE_FAIL: {msg}", file=sys.stderr)
    raise SystemExit(1)


def main() -> int:
    strict = "--strict" in sys.argv[1:]
    here = os.path.dirname(os.path.abspath(__file__))
    candidates = [
        os.environ.get("ETHLIB_PYTHON_PATH", ""),
        os.path.join(os.environ.get("ETHLIB_DIR", ""), "bindings", "python") if os.environ.get("ETHLIB_DIR") else "",
        os.path.abspath(os.path.join(here, "..", "..", "EthLib", "bindings", "python")),
        os.path.abspath(os.path.join(here, "..", "..", "..", "EthLib", "bindings", "python")),
    ]
    ethlib_repo = None
    for ethlib_py in candidates:
        if ethlib_py and os.path.isdir(ethlib_py):
            if ethlib_py not in sys.path:
                sys.path.insert(0, ethlib_py)
            ethlib_repo = os.path.abspath(os.path.join(ethlib_py, "..", ".."))
            break

    try:
        from ethlib.cryptography import keccak as ethlib_keccak
    except Exception as exc:
        if strict:
            fail(f"EthLib Python binding is required in --strict mode ({exc})")
        print(f"PARTIAL_SKIP: EthLib Python binding not available ({exc})")
        return 0

    ethlib_rev = "unknown"
    if ethlib_repo and os.path.isdir(os.path.join(ethlib_repo, ".git")):
        try:
            ethlib_rev = subprocess.check_output(
                ["git", "-C", ethlib_repo, "rev-parse", "--short=12", "HEAD"],
                text=True,
                stderr=subprocess.DEVNULL,
            ).strip()
        except Exception:
            pass

    zero = bytes(200)
    out1_eth = ethlib_keccak.keccak_f1600(zero)
    out1_py = py_keccak_f1600(zero)
    if out1_eth != CASE1_OUT or out1_py != CASE1_OUT:
        fail("Case 1 all-zero vector mismatch against EthLib or Python FIPS 202 reference")

    out4_eth = ethlib_keccak.keccak_f1600(CASE1_OUT)
    out4_py = py_keccak_f1600(CASE1_OUT)
    if out4_eth != CASE4_OUT or out4_py != CASE4_OUT:
        fail("Case 4 chained vector mismatch against EthLib or Python FIPS 202 reference")

    # All 1,600 single-bit inputs, bound to the exact corpus SHA-256 also checked in Rust tests.
    corpus_hash = hashlib.sha256()
    for bit in range(1600):
        buf = bytearray(200)
        buf[bit // 8] = 1 << (bit % 8)
        inp = bytes(buf)
        e_out = ethlib_keccak.keccak_f1600(inp)
        p_out = py_keccak_f1600(inp)
        if e_out != p_out:
            fail(f"single-bit mismatch at bit={bit}")
        corpus_hash.update(e_out)

    digest = corpus_hash.hexdigest()
    if digest != SINGLE_BIT_CORPUS_SHA256:
        fail(f"1600-state corpus SHA-256 mismatch: got {digest}, expected {SINGLE_BIT_CORPUS_SHA256}")

    print(
        f"ETHLIB_ORACLE_OK: rev={ethlib_rev} 2/2 chained EIP vectors + "
        f"1600/1600 single-bit states matched (corpus_sha256={digest[:16]})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

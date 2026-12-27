"""Fetch a landed MEV-Share sequence for offline LEVM replay. Public data only."""

import argparse
import csv
import hashlib
import io
import json
import subprocess
from pathlib import Path

ARCHIVE = "https://flashbots-data.s3.us-east-2.amazonaws.com/protect/mevshare/2026-03/2026-03-24.csv"
DIGEST = "9b15266d7d144b79ce2614190c34c11320de893c94c7001626876cad61c0df89"


def rpc(url, method, *params):
    data = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    raw = subprocess.check_output(
        [
            "curl",
            "-fsS",
            "--max-time",
            "45",
            "--retry",
            "2",
            "-H",
            "Content-Type: application/json",
            "--data",
            data,
            url,
        ]
    )
    reply = json.loads(raw)
    if reply.get("result") is None:
        raise ValueError(f"{method} unavailable: {reply.get('error')}")
    return reply["result"]


def fetch(row, url):
    hashes = [row[f"{role}_tx_hash"] for role in ("user", "backrun", "refund")]
    block = rpc(url, "eth_getBlockByNumber", hex(int(row["block_number"])), True)
    txs = [tx["hash"] for tx in block["transactions"]]
    start = txs.index(hashes[0])
    if (
        row["is_mevshare"] != "true"
        or row["block_hash"] != block["hash"]
        or txs[start : start + 3] != hashes
    ):
        raise ValueError(
            "expected a contiguous user, backrun and refund in the archived block"
        )
    return {
        "block": block,
        "block_hash": row["block_hash"],
        "hashes": hashes,
        "receipts": rpc(url, "eth_getBlockReceipts", block["hash"]),
        "traces": [
            rpc(url, "debug_traceTransaction", h, {"tracer": "prestateTracer"})
            for h in hashes
        ],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="keep outside Git")
    parser.add_argument("--rpc", default="https://eth.drpc.org")
    parser.add_argument("--row", type=int, default=0)
    args = parser.parse_args()
    raw = subprocess.check_output(["curl", "-fsS", "--max-time", "30", ARCHIVE])
    if hashlib.sha256(raw).hexdigest() != DIGEST:
        raise ValueError("archive checksum mismatch")
    rows = list(csv.DictReader(io.StringIO(raw.decode())))
    args.output.write_text(json.dumps(fetch(rows[args.row], args.rpc)))


if __name__ == "__main__":
    main()

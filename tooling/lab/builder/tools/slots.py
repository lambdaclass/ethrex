"""Verify canonical replays and collect warm witness search curves."""

import argparse
import csv
import hashlib
import json
import subprocess
import tempfile
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("replay")
parser.add_argument("traces", type=Path)
parser.add_argument("results", type=Path)
parser.add_argument("--runs", type=int, default=4)
args = parser.parse_args()
args.results.mkdir(parents=True, exist_ok=True)


def execute(*argv):
    return subprocess.check_output(
        [args.replay, *map(str, argv)], text=True
    ).splitlines()


with (
    tempfile.TemporaryDirectory() as tmp,
    (args.results / "canonical.csv").open("w") as canonical,
    (args.results / "slots.csv").open("w") as slots,
):
    blocks = csv.writer(canonical, lineterminator="\n")
    data = csv.writer(slots, lineterminator="\n")
    blocks.writerow(
        [
            "block",
            "hash",
            "root",
            "transactions",
            "gas",
            "bytes",
            "beneficiary_balance_wei",
            "trace_sha256",
        ]
    )
    data.writerow(
        [
            "run",
            "policy",
            "block",
            "deadline_ms",
            "active",
            "ready_us",
            "transactions",
            "gross_wei",
            "request_bytes",
            "discarded",
        ]
    )
    for line in Path("fixtures/SHA256SUMS").read_text().splitlines():
        number = line.split()[1].split(".")[0]
        trace = args.traces / f"{number}.json"
        path = Path(tmp) / f"{number}.json"
        (row,) = execute("payload", number, "all", path)
        fields = row.split(",")
        payload, hashes, _, requests = json.loads(path.read_text())["params"]
        if (
            payload["blockHash"] != fields[1]
            or len(payload["transactions"]) != int(fields[3])
            or int(payload["blobGasUsed"], 16) != len(hashes) * 131072
            or any(len(bytes.fromhex(r[2:])) <= 1 for r in requests)
        ):
            raise ValueError("invalid engine request")
        blocks.writerow([*fields, hashlib.sha256(trace.read_bytes()).hexdigest()])
    for i in range(args.runs):
        for line in Path("fixtures/SHA256SUMS").read_text().splitlines():
            number = line.split()[1].split(".")[0]
            for policy in (
                ("search", "parallel") if i % 2 == 0 else ("parallel", "search")
            ):
                rows = execute("orders", policy, args.traces / f"{number}.json")
                if [int(r.split(",")[1]) for r in rows] != [5, 10, 20, 50, 100]:
                    raise ValueError("missing deadline")
                for row in rows:
                    data.writerow([i + 1, policy, *row.split(",")])
                slots.flush()

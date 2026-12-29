"""Time old, fork-only and early-candidate policies with the same two logical CPUs."""

import argparse
import csv
import hashlib
import subprocess
import sys
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("original")
    parser.add_argument("new")
    parser.add_argument("cases", type=Path)
    parser.add_argument("traces", type=Path)
    args = parser.parse_args()
    pooled = sorted(args.cases.glob("*-pooled.json"))
    with Path("results/orders/canonical.csv").open() as source:
        historical = []
        for row in csv.DictReader(source):
            path = args.traces / (row["block"] + ".json")
            if hashlib.sha256(path.read_bytes()).hexdigest() != row["trace_sha256"]:
                raise ValueError("different first sightings")
            historical.append(path)
    if len(pooled) != 5 or len(historical) != 10:
        raise ValueError("incomplete workload")
    out = csv.writer(sys.stdout, lineterminator="\n")
    out.writerow(
        [
            "set",
            "round",
            "variant",
            "block",
            "deadline_ms",
            "active",
            "ready_us",
            "txs",
            "gross_wei",
            "bytes",
            "discarded",
        ]
    )
    for label, paths, mode in [
        ("pooled", pooled, "conflict"),
        ("public", historical, "parallel"),
    ]:
        arms = [
            ("original", args.original, mode),
            ("fork", args.new, mode),
            ("early", args.new, "early"),
        ]
        for path in paths:
            for direction in range(4):
                for name, exe, policy in arms[:: (-1) ** direction]:
                    rows = subprocess.check_output(
                        [exe, "orders", policy, path], text=True
                    ).splitlines()
                    if [int(r.split(",")[1]) for r in rows] != [5, 10, 20, 50, 100]:
                        raise ValueError("incomplete replay")
                    for row in rows:
                        out.writerow([label, direction + 1, name, *row.split(",")])
                    sys.stdout.flush()


if __name__ == "__main__":
    main()

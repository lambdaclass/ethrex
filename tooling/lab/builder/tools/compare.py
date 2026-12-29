"""Run the actual Flashbots ordering algorithms on the transfer control."""

import argparse
import csv
import json
import subprocess
import sys
from pathlib import Path

p = argparse.ArgumentParser()
p.add_argument("replay")
p.add_argument("driver")
p.add_argument("config")
p.add_argument("traces", type=Path)
p.add_argument("blocks", type=int, nargs="+")
p.add_argument("--capacities", nargs="+", type=int, default=[1, 4, 8, 16])
args = p.parse_args()
out = csv.writer(sys.stdout, lineterminator="\n")
out.writerow(
    [
        "block",
        "eligible",
        "capacity",
        "builder",
        "ethrex_txs",
        "rbuilder_txs",
        "ethrex_gross_wei",
        "rbuilder_gross_wei",
        "rbuilder_bid_wei",
        "rejected",
    ]
)


def balance(block, indices):
    result = subprocess.check_output([args.replay, "payload", str(block), indices])
    return int(result.split(b",")[-1])


for block in args.blocks:
    base = balance(block, "empty")
    for capacity in args.capacities:
        replay = [
            args.replay,
            "orders",
            "control",
            str(args.traces / f"{block}.json"),
            str(capacity),
        ]
        source = subprocess.check_output(replay)
        data = json.loads(source)
        ids = dict(data["index"])
        for builder in ("mp-ordering", "mgp-ordering", "parallel"):
            raw = subprocess.check_output(
                [args.driver, args.config, builder], input=source
            )
            control = json.loads(raw.splitlines()[-1])
            selected = [ids[h] for h in control["hashes"]]
            if len(selected) > capacity or len(set(selected)) != len(selected):
                raise ValueError("invalid control selection")

            # Re-execute rbuilder's chosen order against the actual parent,
            # without importing its synthetic fee recipient or payout.
            gross = balance(block, ",".join(map(str, selected)) or "empty") - base
            if gross != int(control["gross"]):
                raise ValueError(f"gross mismatch for {block} {builder}")
            out.writerow(
                [
                    block,
                    len(ids),
                    capacity,
                    builder,
                    len(data["ethrex_hashes"]),
                    len(selected),
                    data["ethrex_gross"],
                    gross,
                    control["bid"],
                    control["simulation_errors"],
                ]
            )
            sys.stdout.flush()

"""Re-run sender prefix optimization against a recorded control. No rbuilder timings."""

import csv
import json
import subprocess
import sys
from collections import defaultdict
from pathlib import Path

replay, traces, paired = sys.argv[1:]
groups = defaultdict(dict)
with open(paired) as f:
    for row in csv.DictReader(f):
        case = (row["block"], row["capacity"])
        if row["builder"] in groups[case]:
            raise ValueError("duplicate arm")
        groups[case][row["builder"]] = row
writer = csv.writer(sys.stdout, lineterminator="\n")
writer.writerow(
    [
        "block",
        "capacity",
        "eligible",
        "greedy_wei",
        "optimum_wei",
        "best_rbuilder_wei",
        "retained",
        "predictions",
        "greedy_indices",
        "optimized_indices",
    ]
)
for (block, cap), rows in groups.items():
    if set(rows) != {"parallel", "mp-ordering", "mgp-ordering"}:
        raise ValueError("missing rbuilder arm")
    plan = json.loads(
        subprocess.check_output(
            [replay, "orders", "control", str(Path(traces) / f"{block}.json"), cap]
        )
    )
    best = max(int(row["rbuilder_gross_wei"]) for row in rows.values())
    if any(
        row["ethrex_gross_wei"] != plan["ethrex_gross"]
        or int(row["eligible"]) != len(plan["orders"])
        for row in rows.values()
    ) or max(best, int(plan["ethrex_gross"])) > int(plan["optimum"]):
        raise ValueError("inconsistent input or bound")
    writer.writerow(
        [
            block,
            cap,
            len(plan["orders"]),
            plan["ethrex_gross"],
            plan["optimum"],
            best,
            plan["retained"],
            plan["hits"],
            " ".join(map(str, plan["greedy_indices"])),
            " ".join(map(str, plan["optimized_indices"])),
        ]
    )

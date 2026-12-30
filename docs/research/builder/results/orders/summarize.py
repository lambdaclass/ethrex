"""Validate coverage and derive the economic and readiness results."""

import csv
from pathlib import Path

here = Path(__file__).parent


def read(name):
    with (here / f"{name}.csv").open() as f:
        return list(csv.DictReader(f))


canonical = read("canonical")
blocks = {r["block"] for r in canonical}
print(
    "Canonical blocks",
    len(blocks),
    "transactions",
    sum(int(r["transactions"]) for r in canonical),
)
paired = read("paired")
oracle = read("optima")
groups = {(r["block"], r["capacity"]): r for r in oracle}
if len(groups) != 28 or len(oracle) != 28 or len(paired) != 84:
    raise ValueError("expected 7 blocks by 4 budgets by 3 rbuilder configurations")
for key, row in groups.items():
    arms = [p for p in paired if (p["block"], p["capacity"]) == key]
    best = max(int(p["rbuilder_gross_wei"]) for p in arms)
    if {p["builder"] for p in arms} != {
        "mp-ordering",
        "mgp-ordering",
        "parallel",
    } or best != int(row["best_rbuilder_wei"]):
        raise ValueError(f"mismatched comparison {key}")
    if best > int(row["optimum_wei"]) or any(
        p["ethrex_gross_wei"] != row["greedy_wei"] for p in arms
    ):
        raise ValueError(f"inconsistent scores {key}")
    if row["greedy_wei"] != row["optimum_wei"]:
        print(
            "Greedy shortfall",
            key,
            int(row["optimum_wei"]) - int(row["greedy_wei"]),
            "wei",
        )
print(
    "Equal to best rbuilder",
    sum(r["best_rbuilder_wei"] == r["optimum_wei"] for r in oracle),
    "of",
    len(oracle),
)
largest = [r for r in oracle if r["capacity"] == "16"]
print(
    "Shadow matches",
    sum(int(r["predictions"]) for r in largest),
    "of",
    sum(int(r["retained"]) for r in largest),
)
slots = read("slots")
keys = {
    (r["block"], int(r["run"]), r["policy"], int(r["deadline_ms"])): r for r in slots
}
if len(keys) != 400 or len(slots) != 400:
    raise ValueError("expected 400 distinct deadline observations")
for ms in [5, 10, 20, 50, 100]:
    for policy in ["search", "parallel"]:
        subset = [keys[n, i, policy, ms] for n in blocks for i in range(1, 5)]
        ready = [r for r in subset if r["ready_us"] != "miss"]
        if any(int(r["ready_us"]) > ms * 1000 for r in ready):
            raise ValueError("late result counted")
        print(
            ms,
            policy,
            "ready",
            len(ready),
            "nonempty",
            sum(int(r["transactions"]) > 0 for r in ready),
            "of",
            len(subset),
        )

"""Check matched inputs and summarize candidate batch p50s. Python 3.10+."""
import csv
from pathlib import Path
from statistics import median


def read(run):
    rows = {}
    with Path(__file__).with_name(f"run{run}.csv").open() as f:
        for row in csv.DictReader(f):
            row = {k: int(v) for k, v in row.items()}
            if row["block"] in rows or row["rounds"] != 24:
                raise ValueError(f"unexpected input in run {run}")
            if not 0 <= row["winner"] < row["candidates"]:
                raise ValueError("invalid winner")
            rows[row["block"]] = row
    return rows


runs = [read(i) for i in (1, 2, 3)]
blocks = runs[0].keys()
if len(blocks) != 10 or any(r.keys() != blocks for r in runs):
    raise ValueError("expected the same ten blocks in each run")
for block in blocks:
    if any(len({r[block][k] for r in runs}) != 1 for k in runs[0][block] if not k.endswith("_ns")):
        raise ValueError(f"inputs or winner differ for {block}")

arms = ["merged", "hybrid", "native", "deferred"]
print("Block, batch p50 ms", *arms)
for block in blocks:
    print(block, *(f"{median(r[block][a + '_ns'] for r in runs)/1e6:.3f}" for a in arms))

for name, keep in [("shared", True), ("no prefix", False)]:
    selected = [b for b in blocks if bool(runs[0][b]["prefix"]) == keep]
    print(name, len(selected), "blocks", sum(runs[0][b]["candidates"] for b in selected), "candidates")
    for a, b in [("hybrid", "merged"), ("native", "merged"), ("native", "hybrid"),
                 ("hybrid", "deferred")]:
        ratios = [[r[n][a+"_ns"]/r[n][b+"_ns"] for r in runs] for n in selected]
        deltas = [median(row)-1 for row in ratios]
        totals = [sum(r[n][a+"_ns"] for n in selected)/sum(r[n][b+"_ns"] for n in selected) for r in runs]
        print(f"{a} vs {b}: {sum(d<0 for d in deltas)}/{len(selected)} faster, "
              f"{sum(max(row)<1 for row in ratios)} every run, "
              f"median {median(deltas)*100:+.2f}%, summed {(median(totals)-1)*100:+.2f}%")

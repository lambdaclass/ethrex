"""Recompute the reported comparisons using only the saved CSVs."""
import csv
from pathlib import Path
from statistics import median

HERE = Path(__file__).parent


def read(name, size=30):
    cases = {}
    for i in range(1, 4):
        with (HERE / f"{name}{i}.csv").open() as f:
            seen = set()
            for row in csv.DictReader(f):
                if size == 16:
                    key = (row["block"], row["entries"], row["query"], row["matched"])
                    rounds = 100
                else:
                    key = tuple(int(row[k]) for k in ("block", "prefix", "suffix", "suffix_gas"))
                    rounds = 24
                if key in seen or int(row["rounds"]) != rounds:
                    raise ValueError(f"duplicate or invalid row in {name}{i} at {key}")
                seen.add(key)
                cases.setdefault(key, []).append(row)
            if len(seen) != size or seen != cases.keys():
                raise ValueError(f"inconsistent cases in {name}{i}")
    return cases


def compare(label, lhs, rhs, column="index_levm_ns", control="index_levm_ns"):
    if lhs.keys() != rhs.keys():
        raise ValueError(f"unmatched cases for {label}")
    ratios = [
        [int(a[column]) / int(b[control]) for a, b in zip(lhs[k], rhs[k], strict=True)]
        for k in lhs
    ]
    changes = [median(row) for row in ratios]
    print(f"{label:<38} {sum(r < 1 for r in changes)}/{len(ratios)} faster, "
          f"{sum(max(row) < 1 for row in ratios)} faster every run, "
          f"median change {100 * (median(changes) - 1):+.2f}%")


base, new, off, held = [read(name) for name in ("base", "run", "uncached", "held")]
compare("new vs previous", new, base)
compare("new without parent cache vs previous", off, base)
compare("new vs parent cache disabled", new, off)
compare("new vs previous lookup", new, base, "index_ns", "index_ns")
for label, data in [("previous", base), ("new", new), ("additional", held)]:
    compare(f"{label} vs rbuilder cache + LEVM", data, data, control="rb_cache_levm_ns")
    compare(f"{label} vs rbuilder cache + REVM", data, data, control="rb_cache_revm_ns")

# Give expensive cases more weight by summing p50s once per case per run.
for label, data in [("original", new), ("additional", held)]:
    totals = [[sum(int(rows[i][column]) for rows in data.values())
               for i in range(3)]
              for column in ("index_levm_ns", "rb_cache_levm_ns", "rb_cache_revm_ns")]
    print(label, "sum of p50s, median across runs (ms)", [round(median(t)/1e6, 2) for t in totals])
    for other in totals[1:]:
        print("median change in sum of p50s",
              f"{100 * (median(x/y for x, y in zip(totals[0], other)) - 1):+.2f}%")

before, after = read("before_scale", 16), read("scale", 16)
if before.keys() != after.keys():
    raise ValueError("lookup cases differ")
print("256 lengths, p50 ns (previous, new, rbuilder)")
for k in after:
    if k[1] == "256":
        print(k[2], *(median(int(row[col]) for row in cases[k]) for cases, col in
                      [(before, "index_ns"), (after, "index_ns"), (after, "rb_cache_ns")]))

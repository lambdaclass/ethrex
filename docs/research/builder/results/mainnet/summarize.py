"""Summarize paired case medians from the three saved replays."""
import csv
from pathlib import Path
from statistics import median

def read(path):
    with path.open() as f:
        rows = list(csv.DictReader(f))
    result = {}
    for row in rows:
        key = tuple(int(row[k]) for k in ('block', 'prefix', 'suffix'))
        if key in result:
            raise ValueError(f"duplicate case {key}")
        result[key] = {k: int(v) for k, v in row.items()}
    return result

runs = [read(Path(__file__).with_name(f"run{i}.csv")) for i in range(1, 4)]
if len(runs[0]) != 30 or any(run.keys() != runs[0].keys() for run in runs):
    raise ValueError("expected the same 30 cases in each run")
for case in runs[0]:
    if len({(r[case]['rounds'], r[case]['suffix_gas']) for r in runs}) != 1:
        raise ValueError(f"inconsistent cases at {case}")

for a, b in [('index_ns', 'rb_cache_ns'), ('index_levm_ns', 'rb_cache_levm_ns'),
             ('index_levm_ns', 'rb_cache_revm_ns')]:
    print(f"{a} against {b}")
    for name, keep in [('all', lambda k: True), ('short', lambda k: k[-1]<=8),
                       ('long', lambda k: k[-1]>8)]:
        rows = [[r[k][a]/r[k][b] for r in runs] for k in runs[0] if keep(k)]
        ratios = [median(row) for row in rows]
        print(f"{name:<6} {sum(v<1 for v in ratios)}/{len(rows)} lower, "
              f"{sum(max(row)<1 for row in rows)} lower in all runs, "
              f"median change {(median(ratios)-1)*100:+.2f}%, "
              f"median speedup {median(1/v for v in ratios):.2f}x")

scale = [list(csv.DictReader(Path(__file__).with_name(f"scale{i}.csv").open())) for i in range(1, 4)]
print("256 entries, lookup only, median microseconds across runs")
for rows in zip(*scale, strict=True):
    if len({(r['entries'],r['query'],r['matched']) for r in rows}) != 1:
        raise ValueError("scale runs disagree")
    if rows[0]['entries'] == '256':
        print(rows[0]['query'], *(median(int(r[k]) for r in rows)/1000 for k in ('index_ns','rb_cache_ns')))

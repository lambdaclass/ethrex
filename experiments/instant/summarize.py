"""Validate cold replay output and estimate uncompressed wire time in seconds."""
import csv
import math
import statistics
import sys

def summarize(path):
    with open(path) as data:
        rows = [list(map(int, row[1:])) for row in csv.reader(data) if row and row[0] == "PAGES"]
    startup, *blocks = rows
    if len(startup) != 2 or startup[0] != 0 or [r[0] for r in blocks] != list(range(26723628, 26723921)):
        raise ValueError("expected startup followed by all 293 Mainnet blocks in order")
    for n, pages, chunks, fresh, b4, b64, b128, cold in blocks:
        if not (0 <= fresh <= pages and chunks <= pages <= 16*chunks
                and fresh*4096 == b4 and chunks*65536 == cold
                and 0 <= b64 <= min(cold, fresh*65536) and b64 % 65536 == 0
                and 0 <= b128 <= 2*b64 and b128 % 131072 == 0):
            raise ValueError(f"inconsistent counts at {n}")
    print(f"Startup read {startup[1]} distinct state pages")
    print("metric,mean,p50,p95,p99,max,worst_block,max_s_1Gbps,max_s_10Gbps")
    for i, name in enumerate(["pages", "chunks64", "new_pages", "new_bytes4",
                              "new_bytes64", "new_bytes128", "uncached_bytes64"], 1):
        values = sorted(r[i] for r in blocks)
        peak = values[-1]
        worst = max(blocks, key=lambda r: r[i])[0]
        quantiles = [values[math.ceil(q*len(values))-1] for q in (0.5, 0.95, 0.99)]
        seconds = [f"{peak*8/rate:.5f}" for rate in (1e9, 1e10)] if i >= 4 else ["", ""]
        print(name, f"{statistics.mean(values):.2f}", *quantiles, peak, worst, *seconds, sep=",")

if __name__ == "__main__":
    summarize(sys.argv[1])

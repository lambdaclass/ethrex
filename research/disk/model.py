"""Reconcile lab byte counts and price an alternative state file. Python 3.10+."""
import csv
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
G = 2**30


def read(name):
    with (HERE / (name + ".tsv")).open() as f:
        return list(csv.reader(f, delimiter="\t"))


def show(label, n):
    print(f"{label:31} {n:16,} {n / G:9.3f}")


s = Counter()
for area, field, value in read("state"):
    s[field] += int(value)
assert sum(v for k, v in s.items() if k.startswith("bytes.")) == s["total"]
assert s["test.raw"] == s["bytes.slot_values"] + s["count.slots"]
history = read("history")
fields = history[1][1:]
tables = {r[0]: dict(zip(fields, map(int, r[1:]))) for r in history[2:19]}
files = {path: int(size) for kind, path, size in history[19:-2] if kind == "file"}
logical, allocated = map(int, history[-2][1:])
records, payload, framing, header = map(int, history[-1][1:])
assert len(tables) == 17
assert framing == records * 40
assert files["ethrexdb.code"] == payload + framing + header
assert files["ethrexdb.dat"] == s["total"]
assert files["chain_history/manifest.bin"] == int(history[0][1]) + sum(
    t["mem"] + t["descriptors"] for t in tables.values()
)
total = sum(files.values()) - files["chain_history/manifest.bin"] + int(history[0][1])
print("History by physical table, including its manifest entries and referenced runs")
outside = 0
for name, t in tables.items():
    size = sum(t[k] for k in (
        "mem", "descriptors", "sst_data", "bloom", "sparse", "footer",
        "segment_payload", "segment_frame",
    ))
    show(name, size)
    total += size
    outside += t["outside_manifest"]
assert total + outside == logical
show("SSTs outside manifest", outside)
show("Regular files", logical)
show("Allocation excess", allocated - logical)
print("\nNon-overlapping state buckets")
groups = {
    "accounts": "acct_keys acct_flags balance nonce code_hash storage_root",
    "storage": "slot_keys slot_values",
    "account anchors": "T4_keys T4_values",
    "storage anchors": "T5_keys T5_values",
    "leaf gaps": "row_slack column_slack",
    "directories": "acct_dir slot_dir anchor_dir",
    "leaf metadata and generations": "owners prefix leaf_header column_info generation",
    "branches and fanout": "fanout branch_used branch_slack",
    "roots, list and extents": "pages",
}
state = 0
for label, keys in groups.items():
    size = sum(s["bytes." + k] for k in keys.split())
    show(label, size)
    state += size
assert state == s["total"]
show("State", state)

# Prior jobs 957, 917 and 1052. Compare regular-file lengths throughout.
repack, fewer, compact = 168043397243, 141943412907, 160126461555
combined = fewer + compact - repack
state64 = 115084533760  # job 997, matching threshold-64 trial
print("\nExisting experiments")
for name, n in (("Repack", repack), ("Fewer anchors", fewer),
                ("Compact history", compact), ("Combined (estimate)", combined)):
    show(name, n)
# Keep all non-state files in the combined projection, including v2 code.
print("\nCold state model with all headers")
accounts = (29 * s["count.accounts"] + s["encoded"] +
            sum(s["bytes." + k] for k in
                ("acct_flags", "nonce", "balance", "storage_root", "generation")))
values = s["test.zstd3"]
anchors = 5871000000  # rounded T4+T5 at threshold 64, job 997
metadata, hot = 2 * G, 4 * G  # assumptions, sensitivity below
other = combined - state64
for label, n in (("Accounts and generations", accounts), ("Value frames", values),
                 ("Anchors", anchors), ("Routing and framing", metadata),
                 ("Hot data and churn", hot), ("Non-state", other)):
    show(label, n)
slots = s["count.slots"]
# Conservative hits from the earlier Clone full pass on convertible leaves.
# Force every other slot to a full literal, even where v6 used prefix compression.
for minimum, distinct, hits in [(2, 90025859, 653210402), (4, 28363957, 514356720),
                                (8, 9649462, 422072310)]:
    keys = (slots - hits) * 32 + 4 * hits + 32 * distinct + (slots + 7) // 8
    estimate = accounts + keys + values + anchors + metadata + hot + other
    show(f"Min {minimum} slot stream", keys)
    show(f"Min {minimum} projected total", estimate)
    if minimum == 2:
        two_use_keys = keys
        show("Stress (+4 hot, +2 routing, +15% value)", estimate + 6 * G + values * 15 // 100)
        show("Fresh headroom", 100 * G - estimate)
        for row in read("code"):
            show(row[0] + " code + modeled index", int(row[4]))
        clustered = int(read("code")[1][4])
        show("Optional code delta vs v2", 6955298816 - clustered)
print("\nSync")
for job, _, _, written, staging, final, dat in read("sync")[1:]:
    written, final = int(written), int(final)
    print(f"{job} {written / G:.3f} GiB device / {final / G:.3f} GiB final = {written / final:.3f}x")
    print(f"    Staging {int(staging) / 1024:.3f} GiB, full overlap scenario "
          f"{int(staging) / 1024 + final / G:.3f} GiB")
    if job == "1045":
        base = accounts + values + anchors + metadata + hot
        show("Hybrid with cold state only", final - int(dat) + base + two_use_keys)

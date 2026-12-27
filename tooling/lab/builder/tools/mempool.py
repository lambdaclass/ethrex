"""Extract public first sightings matched to signed fixture transactions. Python 3.11+, duckdb 1.4.4."""

import argparse
import datetime as dt
import gzip
import json
from pathlib import Path

import duckdb

parser = argparse.ArgumentParser()
parser.add_argument(
    "directory", type=Path, help="directory containing YYYY-MM-DD.parquet archives"
)
parser.add_argument("output", type=Path)
args = parser.parse_args()
args.output.mkdir(parents=True, exist_ok=True)
db = duckdb.connect()
for line in Path("fixtures/SHA256SUMS").read_text().splitlines():
    _, name = line.split()
    with gzip.open(Path("fixtures") / name) as f:
        h = json.load(f)["blocks"][0]["header"]
    number = int(h["number"], 16)
    start = int(h["timestamp"], 16)
    day = dt.datetime.fromtimestamp(start, dt.UTC).date()
    path = args.directory / f"{day}.parquet"
    rows = db.execute(
        """
        SELECT lower(hash), min(epoch_ms(timestamp)) AS first_seen
        FROM read_parquet(?) WHERE includedAtBlockHeight = ?
        GROUP BY 1 ORDER BY first_seen, 1
    """,
        [str(path), number],
    ).fetchall()
    events = [
        {"id": tx, "at_ms": t, "txs": [tx], "allow_reverts": True} for tx, t in rows
    ]
    trace = {
        "block": number,
        "parent": h["parentHash"],
        "start_ms": start * 1000,
        "events": events,
    }
    (args.output / f"{number}.json").write_text(
        json.dumps(trace, separators=(",", ":")) + "\n"
    )
    print(number, len(rows), sum(t <= start * 1000 for _, t in rows))

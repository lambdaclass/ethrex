"""Fetch shared mainnet headers for rbuilder. The replay binary verifies ancestry."""

import argparse
import json
import subprocess
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--rpc", default="https://ethereum-rpc.publicnode.com")
    args = parser.parse_args()
    args.directory.mkdir(parents=True, exist_ok=True)
    numbers = set()
    for row in Path("fixtures/SHA256SUMS").read_text().splitlines():
        height = int(row.split()[1].split(".")[0])
        numbers.update(range(height - 256, height))
    missing = sorted(n for n in numbers if not (args.directory / f"{n}.json").exists())
    for offset in range(0, len(missing), 20):
        batch = missing[offset : offset + 20]
        data = [
            {
                "id": n,
                "method": "eth_getHeaderByNumber",
                "params": [hex(n)],
                "jsonrpc": "2.0",
            }
            for n in batch
        ]
        raw = subprocess.check_output(
            [
                "curl",
                "-fsS",
                "--retry",
                "3",
                "--max-time",
                "30",
                "-H",
                "Content-Type: application/json",
                "--data",
                json.dumps(data),
                args.rpc,
            ]
        )
        rows = json.loads(raw)
        if sorted(x["id"] for x in rows) != batch:
            raise ValueError("missing header")
        for item in rows:
            n = item["id"]
            if not item.get("result") or int(item["result"]["number"], 16) != n:
                raise ValueError(f"unavailable header {n}")
            (args.directory / f"{n}.json").write_text(json.dumps(item["result"]))


if __name__ == "__main__":
    main()

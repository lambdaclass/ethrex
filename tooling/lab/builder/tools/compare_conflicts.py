"""Run every trace. Emit one row per comparison, including ties and empty plans."""

import argparse
import json
import subprocess
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("replay")
    parser.add_argument("cases", type=Path)
    args = parser.parse_args()
    for path in sorted(args.cases.glob("*.json")):
        result = subprocess.check_output([args.replay, "orders", "compare", path])
        row = json.loads(result)
        row["case"] = path.stem
        print(json.dumps(row, separators=(",", ":")), flush=True)


if __name__ == "__main__":
    main()

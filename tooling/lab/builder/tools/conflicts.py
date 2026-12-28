"""Generate controlled overlapping orders. Inclusion and pool overlap do not prove bundling."""

import argparse
import json
from pathlib import Path


def cases(rows):
    for i, second in enumerate(rows):
        assert second["index"] == i
        if not second["success"] or len(second["swaps"]) < 2:
            continue
        prior = [
            j
            for j in second["previous"]
            if rows[j]["success"]
            and set(rows[j]["swaps"]).intersection(second["swaps"])
        ]
        if not prior:
            continue
        j = max(prior)
        # Supply earlier nonce prerequisites from the same two senders as
        # singletons. Never silently assume the canonical state at index j.
        senders = {rows[j]["sender"], second["sender"]}
        deps = [[k] for k in range(i) if k != j and rows[k]["sender"] in senders]
        for label, orders in [
            ("single", [[j], [i]]),
            ("public-first", [[j], [j, i]]),
            ("bundle-first", [[j, i], [j]]),
        ]:
            events = [
                {"id": str(k), "at_ms": 0, "txs": [rows[x]["hash"] for x in indices]}
                for k, indices in enumerate(deps + orders)
            ]
            yield (
                f"{second['block']}-{j}-{i}-{label}",
                {
                    "block": second["block"],
                    "parent": second["parent"],
                    "start_ms": 0,
                    "events": events,
                },
            )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("interactions", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    blocks = {}
    for line in args.interactions.read_text().splitlines():
        row = json.loads(line)
        blocks.setdefault(row["block"], []).append(row)
    for rows in blocks.values():
        pooled = {}
        for name, trace in cases(rows):
            if name.endswith("public-first"):
                for event in trace["events"]:
                    pooled.setdefault(tuple(event["txs"]), len(pooled))
            (args.output / f"{name}.json").write_text(json.dumps(trace))

        if len(pooled) > 5:
            block = rows[0]["block"]
            combined = {
                "block": block,
                "parent": rows[0]["parent"],
                "start_ms": 0,
                "events": [
                    {"id": str(idx), "at_ms": 0, "txs": hashes}
                    for hashes, idx in pooled.items()
                ],
            }
            (args.output / f"{block}-pooled.json").write_text(json.dumps(combined))


if __name__ == "__main__":
    main()

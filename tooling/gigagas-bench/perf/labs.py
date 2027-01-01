"""Compare VALID engine_newPayload calls for the same Mainnet block hashes."""
import json
import statistics
import sys
from collections import defaultdict
from report import percentiles

rows = [row for path in sys.argv[1:] for row in json.load(open(path))["int_engine_new_payload"]]
for tier in ("sigma", "utility"):
    by_client = defaultdict(lambda: defaultdict(list))
    versions = defaultdict(set)
    for row in rows:
        if (tier + "-mainnet-" not in row["meta_client_name"] or row["status"] != "VALID"
                or row["node_class"] != "eip7870-block-builder"):
            continue
        client = row["meta_execution_implementation"].lower()
        versions[client].add(row["meta_execution_version"])
        by_client[client][row["slot"], row["block_hash"]].append(row["duration_ms"])
    shared = by_client["ethrex"].keys() & by_client["nethermind"].keys()
    if not shared:
        sys.exit(f"no matched {tier} observations")
    print(tier, len(shared), min(shared)[0], max(shared)[0])
    for client in ("ethrex", "nethermind"):
        values = [statistics.median(by_client[client][key]) for key in shared]
        print(client, sorted(versions[client]), percentiles(values), statistics.mean(values))

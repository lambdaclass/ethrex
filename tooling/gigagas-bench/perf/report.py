"""Summarize identical Gigagas passes. Nearest-rank latency, aggregate gas/time."""
import json
import math
import sys
from pathlib import Path


def percentiles(values):
    ordered = sorted(values)
    return [ordered[math.ceil(q * len(ordered)) - 1] for q in (.5, .95, .99)]


def summarize(paths):
    samples = []
    reference = None
    durable_ms = 0
    for path in paths:
        report, = json.loads(Path(path).read_text())["reports"]
        hw = report["hardware"]
        blocks = report["blocks"]
        key = (report["config"], hw, "profile" in blocks[0],
               [(b["block_number"], b["gas_used"], b["state_root"], b["receipts_root"])
                for b in blocks])
        if reference is not None and key != reference:
            raise ValueError(f"hardware, workload, profiling mode or roots differ in {path}")
        reference = key
        if hw["storage_engine"] != "ethrexdb-v6" or hw["parallel_bal_enabled"] == report["workload"].startswith("osaka-"):
            raise ValueError("expected EthrexDB and matching fork/BAL mode")
        required = ["e2e_state_roots_verified", "e2e_receipts_recomputed_verified",
                    "e2e_persistence_drained", "e2e_durable_checkpoint_verified",
                    "exec_only_receipts_and_gas_verified"]
        if report["config"].get("compare_sequential"):
            required.append("sequential_parity_verified")
        if (any(report["verification"].get(k) is not True for k in required)
                or len(blocks) != report["config"]["blocks"]):
            raise ValueError(f"incomplete verification in {path}")
        samples.extend(blocks)
        durable_ms += report["total_e2e_durable_ms"]
    gas = sum(b["gas_used"] for b in samples)
    execution = [b["exec_ms"] for b in samples]
    imports = [b["e2e_pipeline_ms"] + b["e2e_fcu_ms"] for b in samples]
    rows = {"exec": execution, "import_fcu": imports,
            "pipeline": [b["e2e_pipeline_ms"] for b in samples],
            "fcu": [b["e2e_fcu_ms"] for b in samples]}
    if "profile" in samples[0]:
        for name in samples[0]["profile"]:
            rows[name] = [b["profile"][name] for b in samples if b["profile"][name] is not None]
        rows["import_drained"] = [x + y for x, y in zip(imports, rows["persist_wait_ms"], strict=True)]
    return {
        "blocks": len(samples),
        "mgas_s": {"exec": gas / sum(execution) / 1000,
                   "import_fcu": gas / sum(imports) / 1000,
                   "durable": gas / durable_ms / 1000},
        "ms": {k: dict(zip(("p50", "p95", "p99"), percentiles(v)), n=len(v))
               for k, v in rows.items() if v},
    }


if __name__ == "__main__":
    if not sys.argv[1:]:
        sys.exit("usage: report.py PASS.json [REPEAT.json ...]")
    print(json.dumps(summarize(sys.argv[1:]), indent=2))

import json
import tempfile
import unittest
from pathlib import Path

from report import comparison, percentiles, summarize


class ReportTests(unittest.TestCase):
    def test_nearest_rank(self):
        self.assertEqual(percentiles(range(100, 0, -1)), [50, 95, 99])

    def test_paired_latency_and_repeat_validation(self):
        blocks = [
            dict(block_number=i, state_root="s", receipts_root="r", gas_used=21000,
                 exec_ms=1, e2e_pipeline_ms=x, e2e_fcu_ms=10-x)
            for i, x in enumerate([2, 8])
        ]
        report = dict(workload="mixed-defi", hardware=dict(storage_engine="ethrexdb-v6", parallel_bal_enabled=True),
                      config=dict(blocks=2), blocks=blocks, total_e2e_durable_ms=21,
                      verification=dict(e2e_state_roots_verified=True,
                                        e2e_receipts_recomputed_verified=True,
                                        e2e_persistence_drained=True,
                                        e2e_durable_checkpoint_verified=True,
                                        exec_only_receipts_and_gas_verified=True))
        with tempfile.TemporaryDirectory() as tmp:
            a, b = Path(tmp)/"a", Path(tmp)/"b"
            a.write_text(json.dumps({"reports": [report]}))
            result = summarize([a, a])
            self.assertEqual(result["ms"]["import_fcu"]["p50"], 10)
            self.assertEqual(result["mgas_s"], dict(exec=21, import_fcu=2.1, durable=2))
            blocks[0]["e2e_fcu_ms"] = 20
            b.write_text(json.dumps({"reports": [report]}))
            runs = comparison([a, b], per_run=True)["runs"]
            self.assertEqual([r["ms"]["import_fcu"]["p95"] for r in runs], [10, 22])
            self.assertEqual([r["ms"]["fcu"]["p95"] for r in runs], [8, 20])
            self.assertEqual([r["ms"]["pipeline"]["p95"] for r in runs], [8, 8])
            report["workload"] = "osaka-cold"
            report["hardware"]["parallel_bal_enabled"] = False
            report["config"]["compare_sequential"] = True
            report["verification"]["sequential_parity_verified"] = True
            b.write_text(json.dumps({"reports": [report]}))
            with self.assertRaisesRegex(ValueError, "no distinct sequential"):
                summarize([b])
            report["config"]["compare_sequential"] = False
            report["verification"]["sequential_parity_verified"] = None
            a.write_text(json.dumps({"reports": [report]}))
            self.assertEqual(summarize([a])["blocks"], 2)
            report["workload"] = "osaka-dirty"
            b.write_text(json.dumps({"reports": [report]}))
            with self.assertRaises(ValueError):
                summarize([a, b])
            report["workload"] = "osaka-cold"
            blocks[0]["receipts_root"] = "changed"
            b.write_text(json.dumps({"reports": [report]}))
            with self.assertRaises(ValueError):
                summarize([a, b])
            report["verification"].pop("e2e_persistence_drained")
            b.write_text(json.dumps({"reports": [report]}))
            with self.assertRaises(ValueError):
                summarize([b])


if __name__ == "__main__":
    unittest.main()

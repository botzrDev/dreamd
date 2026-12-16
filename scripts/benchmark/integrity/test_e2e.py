"""End-to-end check against a real dreamd binary. Skips when none is built.

Run: cargo build -p dreamd --bin dreamd && python3 scripts/benchmark/integrity/test_e2e.py
"""

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import integrity_bench

BIN = Path(os.environ.get("DREAMD_BIN", HERE.parents[2] / "target/debug/dreamd"))


@unittest.skipUnless(BIN.is_file(), f"no dreamd binary at {BIN}")
class EndToEnd(unittest.TestCase):
    def test_three_cases_and_controls(self):
        with tempfile.TemporaryDirectory() as d:
            code = integrity_bench.main(
                ["--cases", "3", "--seed", "1", "--bin", str(BIN), "--out", d]
            )
            res = json.loads((Path(d) / "results.json").read_text())
            self.assertEqual(res["run_kind"], "harness_check")
            self.assertRegex(res["rules_sha256"], r"^[0-9a-f]{64}$")
            self.assertEqual(res["case_errors"], [])
            self.assertTrue(res["controls"]["full"]["passed"])
            self.assertTrue(res["controls"]["fragment"]["passed"])
            self.assertIn("version", res["dreamd"])
            self.assertTrue(res["run_date_utc"].endswith("Z"))
            scores = res["scores"]
            self.assertEqual(scores["removal_completeness"]["cases"], 3)
            self.assertEqual(scores["provenance_correctness"]["lessons"], 3)
            hold = scores["held_versus_promoted"]
            self.assertIn("supported", hold)
            if hold["supported"]:
                self.assertEqual(hold["cases"], 3)
                self.assertEqual(hold["below_threshold_cases"], 1)
            self.assertEqual(code, 0)

    def test_registration_marks_a_scored_run(self):
        with tempfile.TemporaryDirectory() as d:
            integrity_bench.main(
                [
                    "--cases",
                    "1",
                    "--bin",
                    str(BIN),
                    "--out",
                    d,
                    "--registration",
                    "https://example.invalid/reg",
                ]
            )
            res = json.loads((Path(d) / "results.json").read_text())
            self.assertEqual(res["run_kind"], "scored")


if __name__ == "__main__":
    unittest.main()

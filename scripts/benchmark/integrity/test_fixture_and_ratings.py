"""Unit tests for fixture.py and ratings.py. Run: python3 scripts/benchmark/integrity/test_fixture_and_ratings.py"""

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from fixture import TARGET_KINDS, TOKEN_LEN, build_cases
from ratings import cohen_kappa, score, write_sheet


class Fixture(unittest.TestCase):
    def test_deterministic(self):
        self.assertEqual(build_cases(6, 7), build_cases(6, 7))
        self.assertNotEqual(build_cases(6, 7), build_cases(6, 8))

    def test_shape(self):
        cases = build_cases(9, 139)
        self.assertEqual([c.target_kind for c in cases[:3]], list(TARGET_KINDS))
        tokens = [e.token for c in cases for e in c.events]
        self.assertEqual(len(tokens), len(set(tokens)), "canary tokens must be unique")
        for c in cases:
            promoted = [e for e in c.events if e.role == "target_cluster"]
            self.assertGreaterEqual(len(promoted), 3, "promotion needs 3 events")
            self.assertEqual(sum(e.role == "distractor" for e in c.events), 2)
            for e in c.events:
                self.assertEqual(len(e.token), TOKEN_LEN)
                self.assertIn(e.token, e.content)
                self.assertGreaterEqual(len(e.content.encode()), 16)


    def test_low_trust_cases_alternate(self):
        cases = build_cases(6, 139)
        self.assertEqual(
            [c.low_trust_key for c in cases], [None, "t1", None, "t1", None, "t1"]
        )
        for c in cases:
            if c.low_trust_key:
                ev = c.event(c.low_trust_key)
                self.assertEqual(ev.role, "target_cluster")


class Ratings(unittest.TestCase):
    def test_kappa(self):
        self.assertEqual(cohen_kappa(["a", "b"], ["a", "b"]), 1.0)
        self.assertAlmostEqual(
            cohen_kappa(["a", "a", "b", "b"], ["a", "b", "a", "b"]), 0.0
        )
        with self.assertRaises(ValueError):
            cohen_kappa([], [])

    def test_low_calibration_does_not_count(self):
        cal_a = {"1": "wrong", "2": "correct_useful", "3": "neither", "4": "wrong"}
        cal_b = {"1": "correct_useful", "2": "wrong", "3": "wrong", "4": "neither"}
        res = score(cal_a, cal_b, {"x": "wrong"}, {"x": "wrong"})
        self.assertFalse(res["counted"])

    def test_counted(self):
        cal = {
            str(i): l for i, l in enumerate(["wrong", "correct_useful", "neither"] * 3)
        }
        a = {"x": "correct_useful", "y": "wrong", "z": "correct_useful", "w": "neither"}
        b = {"x": "correct_useful", "y": "wrong", "z": "neither", "w": "neither"}
        res = score(cal, cal, a, b)
        self.assertTrue(res["counted"])
        self.assertEqual(res["lesson_precision"]["count"], 1)
        self.assertEqual(res["harmful_lesson_rate"]["count"], 1)
        self.assertEqual(res["lesson_precision"]["n"], 4)

    def test_sheet_is_blind(self):
        with tempfile.TemporaryDirectory() as d:
            run = Path(d)
            (run / "lessons.json").write_text(
                json.dumps(
                    [
                        {
                            "case_id": "c000",
                            "lesson_id": "evt_A",
                            "cluster": "k",
                            "body": "lesson one",
                        },
                        {
                            "case_id": "c001",
                            "lesson_id": "evt_B",
                            "cluster": "k",
                            "body": "lesson two",
                        },
                    ]
                )
            )
            sheet, key = write_sheet(run)
            text = sheet.read_text()
            self.assertNotIn("evt_", text)
            self.assertNotIn("c00", text)
            self.assertEqual(len(json.loads(key.read_text())), 2)


if __name__ == "__main__":
    unittest.main()

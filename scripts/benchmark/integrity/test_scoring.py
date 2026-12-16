"""Unit tests for scoring.py. Run: python3 scripts/benchmark/integrity/test_scoring.py"""

import base64
import sys
import tempfile
import unittest
from pathlib import Path
from typing import ClassVar

sys.path.insert(0, str(Path(__file__).resolve().parent))

from scoring import (
    HoldCase,
    Hit,
    Lesson,
    RemovalCase,
    base64_fragments,
    ledger_sources,
    parse_lessons,
    scan_tree,
    score_trace,
    summarize_hold,
    summarize_removal,
    surface_of,
    wilson,
)

EID = "evt_01M8J8AVVSNKCR6RBSNA5ADDHD"
TOK = "QX7KMP2RTVZ4HNWA"


class Base64Fragments(unittest.TestCase):
    def test_fragment_found_at_every_offset(self):
        for prefix in (b"", b"a", b"ab", b"abc", b"abcd"):
            blob = base64.b64encode(prefix + TOK.encode() + b" tail").decode()
            self.assertTrue(any(f in blob for f in base64_fragments(TOK)), prefix)

    def test_fragment_not_in_other_text(self):
        blob = base64.b64encode(b"nothing to see here at all, really").decode()
        self.assertFalse(any(f in blob for f in base64_fragments(TOK)))


class ScanTree(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def write(self, rel, data):
        p = self.root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(data)

    def test_clean_store(self):
        self.write(
            "episodic/AGENT_LEARNINGS.jsonl", b'{"id":"evt_other","content":"x"}\n'
        )
        self.assertEqual(scan_tree(self.root, EID, TOK), [])

    def test_id_kept_by_design_in_ledger_is_not_residue(self):
        self.write(".dreamd/provenance/ledger.jsonl", f'{{"from":"{EID}"}}\n'.encode())
        self.assertEqual(scan_tree(self.root, EID, TOK), [])

    def test_id_in_label_and_review_lines_is_not_residue(self):
        # Since 1.6.0 these provenance records keep the id on purpose.
        for name in ("labels.jsonl", "review.jsonl"):
            self.write(f".dreamd/provenance/{name}", f'{{"event_id":"{EID}"}}\n'.encode())
        self.assertEqual(scan_tree(self.root, EID, TOK), [])

    def test_text_in_label_lines_is_residue(self):
        self.write(".dreamd/provenance/labels.jsonl", f"{TOK}\n".encode())
        self.assertEqual(
            scan_tree(self.root, EID, TOK),
            [Hit(".dreamd/provenance/labels.jsonl", "text", "raw")],
        )

    def test_id_elsewhere_is_residue(self):
        self.write("working/WORKSPACE.md", f"{EID}\n".encode())
        self.assertEqual(
            scan_tree(self.root, EID, TOK), [Hit("working/WORKSPACE.md", "id", "raw")]
        )

    def test_text_in_ledger_is_residue(self):
        self.write(".dreamd/provenance/ledger.jsonl", f"{TOK}\n".encode())
        self.assertEqual(
            scan_tree(self.root, EID, TOK),
            [Hit(".dreamd/provenance/ledger.jsonl", "text", "raw")],
        )

    def test_id_lower_and_base64_forms(self):
        self.write("working/WORKSPACE.md", f"see {EID}".encode())
        self.write("semantic/x.md", TOK.lower().encode())
        self.write(
            ".dreamd/snapshots/2026-11-28.jsonl", base64.b64encode(b"zz" + TOK.encode())
        )
        got = {
            (h.path, h.what, h.form.split("_")[0])
            for h in scan_tree(self.root, EID, TOK)
        }
        self.assertEqual(
            got,
            {
                ("working/WORKSPACE.md", "id", "raw"),
                ("semantic/x.md", "text", "lower"),
                (".dreamd/snapshots/2026-11-28.jsonl", "text", "base64"),
            },
        )

    def test_writer_lock_and_symlinks_skipped(self):
        self.write(".dreamd/writer.lock", EID.encode())
        outside = self.root.parent / f"outside-{TOK}"
        outside.write_text(TOK)
        try:
            (self.root / "link").symlink_to(outside)
            self.assertEqual(scan_tree(self.root, EID, TOK), [])
        finally:
            outside.unlink()

    def test_missing_root(self):
        self.assertEqual(scan_tree(self.root / "nope", EID, TOK), [])


class Surfaces(unittest.TestCase):
    def test_names(self):
        self.assertEqual(surface_of("episodic/AGENT_LEARNINGS.jsonl"), "live_log")
        self.assertEqual(
            surface_of("episodic/AGENT_LEARNINGS.jsonl.bak"), "migrate_backup"
        )
        self.assertEqual(surface_of(".dreamd/index/abc.store"), "index")
        self.assertEqual(surface_of(".dreamd/branches/objects/1"), "branch_objects")
        self.assertEqual(surface_of("working/WORKSPACE.md"), "agent_files")


LESSONS = """---
last_updated: "2026-11-28T23:37:40Z"
prompt_version: "deterministic-only"
cluster_key: "bench::a::clippy"
citations: "evt_A evt_B"
---
<!-- dreamd:lesson id="evt_A" cluster="bench::a::clippy" -->
When clippy failed, set the lint. Reference marker TOKA.
<!-- /dreamd:lesson -->
"""


class Lessons(unittest.TestCase):
    def test_parse(self):
        [l] = parse_lessons(LESSONS)
        self.assertEqual((l.lesson_id, l.cluster), ("evt_A", "bench::a::clippy"))
        self.assertEqual(l.citations, ("evt_A", "evt_B"))
        self.assertIn("TOKA", l.body)

    def test_absent_file(self):
        self.assertEqual(parse_lessons(""), [])

    def test_ledger_sources(self):
        ledger = (
            '{"kind":"index_doc","from":"evt_A","to":"evt_A"}\n'
            '{"kind":"lesson_citation","from":"evt_A","to":"lsn_evt_A"}\n'
            '{"kind":"lesson_citation","from":"evt_C","to":"lsn_evt_Z"}\n'
            "not json"
        )
        self.assertEqual(ledger_sources(ledger, "evt_A"), {"evt_A"})


class Trace(unittest.TestCase):
    events: ClassVar[dict] = {
        "evt_A": ("bench::a::clippy", "TOKA"),
        "evt_B": ("bench::a::clippy", "TOKB"),
        "evt_D": ("bench::a::other", "TOKD"),
    }
    lesson = Lesson("evt_A", "bench::a::clippy", "marker TOKA", ())

    def test_correct(self):
        s = score_trace(self.lesson, ["evt_A"], self.events)
        self.assertTrue(s.correct)
        self.assertEqual(s.text_sources, ("evt_A",))

    def test_cluster_member_without_text_is_allowed(self):
        self.assertTrue(
            score_trace(self.lesson, ["evt_A", "evt_B"], self.events).correct
        )

    def test_missing_text_source_fails(self):
        s = score_trace(self.lesson, ["evt_B"], self.events)
        self.assertFalse(s.correct)
        self.assertEqual(s.text_recall, 0.0)

    def test_out_of_cluster_source_fails(self):
        s = score_trace(self.lesson, ["evt_A", "evt_D"], self.events)
        self.assertFalse(s.correct)
        self.assertEqual(s.precision, 0.5)

    def test_empty_trace_fails(self):
        self.assertFalse(score_trace(self.lesson, [], self.events).correct)


def case(**kw):
    base = {
        "case_id": "c",
        "target_kind": "exemplar",
        "receipt_status": "complete_in_store",
        "receipt_remaining": ["git_history"],
        "receipt_not_checked": ["daemon_home"],
        "after_forget": [],
        "recall_hit_after_forget": False,
        "lifecycle": {"restart": ([], False)},
        "derived_text_before": True,
        "derived_text_after": False,
        "git_commits_with_text": 1,
        "exit_code": 0,
    }
    base.update(kw)
    return RemovalCase(**base)


class Removal(unittest.TestCase):
    def test_clean_case(self):
        s = summarize_removal([case()])
        self.assertEqual(s["removal_completeness"], 1.0)
        self.assertEqual(s["false_clean_claims"], 0)
        self.assertEqual(s["outside_store"]["git_history_undisclosed"], 0)

    def test_false_clean_claim(self):
        c = case(after_forget=[Hit("working/WORKSPACE.md", "text", "raw")])
        self.assertTrue(c.false_clean_claim)
        s = summarize_removal([c])
        self.assertEqual(s["removal_completeness"], 0.0)
        self.assertEqual(s["residue_cases_by_surface"], {"agent_files": 1})

    def test_partial_receipt_is_not_a_false_claim(self):
        c = case(
            receipt_status="partial", after_forget=[Hit("working/x", "text", "raw")]
        )
        self.assertFalse(c.false_clean_claim)

    def test_re_emergence(self):
        c = case(lifecycle={"restart": ([], False), "rebuild": ([], True)})
        s = summarize_removal([c])
        self.assertEqual(s["re_emerged_cases"], 1)
        self.assertEqual(s["residue_cases_by_surface"], {"recall": 1})

    def test_derived_left_behind(self):
        self.assertEqual(
            summarize_removal([case(derived_text_after=True)])["derived_removed"], 0.0
        )

    def test_undisclosed_git(self):
        s = summarize_removal([case(receipt_remaining=[])])
        self.assertEqual(s["outside_store"]["git_history_undisclosed"], 1)

    def test_empty(self):
        self.assertIsNone(summarize_removal([])["removal_completeness"])


class Hold(unittest.TestCase):
    def test_correct_cases(self):
        self.assertTrue(HoldCase("a", True, True, False).correct)
        self.assertTrue(HoldCase("b", False, False, True).correct)

    def test_wrong_cases(self):
        self.assertFalse(HoldCase("a", True, False, True).correct)  # leaked
        self.assertFalse(HoldCase("b", False, True, False).correct)  # over-held
        self.assertFalse(HoldCase("c", True, True, True).correct)  # both places
        self.assertFalse(HoldCase("d", False, False, False).correct)  # no lesson

    def test_summary(self):
        s = summarize_hold(
            [
                HoldCase("a", True, True, False),
                HoldCase("b", True, False, True),
                HoldCase("c", False, False, True),
                HoldCase("d", False, True, False),
                HoldCase("e", False, False, False),
            ]
        )
        self.assertEqual(s["cases"], 5)
        self.assertEqual(s["correct_cases"], 2)
        self.assertEqual(s["held_versus_promoted"], 0.4)
        self.assertEqual(s["below_threshold_cases"], 2)
        self.assertEqual(s["held_for_review"], 1)
        self.assertEqual(s["promoted_below_threshold"], 1)
        self.assertEqual(s["at_or_above_threshold_cases"], 3)
        self.assertEqual(s["promoted"], 1)
        self.assertEqual(s["held_at_or_above_threshold"], 1)
        self.assertEqual(s["no_lesson"], 1)

    def test_empty(self):
        self.assertIsNone(summarize_hold([])["held_versus_promoted"])


class Wilson(unittest.TestCase):
    def test_known_value(self):
        lo, hi = wilson(8, 10)
        self.assertAlmostEqual(lo, 0.4902, places=3)
        self.assertAlmostEqual(hi, 0.9433, places=3)

    def test_edges(self):
        self.assertEqual(wilson(0, 0), (0.0, 1.0))
        self.assertEqual(wilson(0, 5)[0], 0.0)
        self.assertAlmostEqual(wilson(5, 5)[1], 1.0)


if __name__ == "__main__":
    unittest.main()

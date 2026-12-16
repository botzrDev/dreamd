"""Pure scoring for the memory integrity benchmark (DMD-139).

Nothing here runs dreamd. The runner (`integrity_bench.py`) collects raw
observations per case; these functions turn them into the three scores.
Every function is deterministic and unit-tested in `test_scoring.py`.
"""

from __future__ import annotations

import base64
import json
import math
import os
import re
from collections.abc import Iterable
from dataclasses import dataclass
from pathlib import Path

# Files that keep a forgotten event's id on purpose (docs/provenance.md). They
# must never hold its text. Since 1.6.0 the label evidence (one line per
# event, ids and labels only) and the review decisions are provenance records
# too, covered by the signed stored roots; the forget receipt lists
# labels.jsonl under `verification.kept_by_design`. The harness keeps its own
# list rather than trusting the receipt's.
KEPT_BY_DESIGN = (
    ".dreamd/provenance/ledger.jsonl",
    ".dreamd/provenance/removals.jsonl",
    ".dreamd/provenance/roots.jsonl",
    ".dreamd/provenance/labels.jsonl",
    ".dreamd/provenance/review.jsonl",
)
SKIP_FILES = (".dreamd/writer.lock",)


# ── residue patterns ──────────────────────────────────────────────────────


def base64_fragments(token: str) -> list[str]:
    """Base64 text that any base64 encoding of a stream holding `token` contains.

    A token can start at any of three byte offsets inside a base64 group. For
    each offset, keep only the output characters that depend on token bytes
    alone, so the fragment is a true substring of the encoded stream.
    """
    raw = token.encode()
    out: list[str] = []
    for k in range(3):
        enc = base64.b64encode(b"\0" * k + raw).decode()
        first_group = -(-k // 3)
        last_group = (k + len(raw)) // 3
        frag = enc[first_group * 4 : last_group * 4]
        if len(frag) >= 8:
            out.append(frag)
    return out


def residue_patterns(token: str) -> dict[str, bytes]:
    """Byte patterns for one canary token: raw, lower case, base64."""
    pats = {"raw": token.encode(), "lower": token.lower().encode()}
    for i, frag in enumerate(base64_fragments(token)):
        pats[f"base64_{i}"] = frag.encode()
    return pats


@dataclass(frozen=True)
class Hit:
    path: str  # relative to the scanned root
    what: str  # "id" or "text"
    form: str  # pattern name


def scan_tree(root: Path, event_id: str, token: str) -> list[Hit]:
    """Read every regular file under `root` and report where the event remains.

    The id is not residue in the provenance files that keep it by design. The
    text (canary token) is residue everywhere. Symlinks are not followed.
    Tantivy segment files are compressed, so this byte scan can miss index
    copies; the runner adds a recall probe for those.
    """
    hits: list[Hit] = []
    text_pats = residue_patterns(token)
    id_b = event_id.encode()
    if not root.exists():
        return hits
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        dirnames.sort()
        for name in sorted(filenames):
            p = Path(dirpath) / name
            if p.is_symlink() or not p.is_file():
                continue
            rel = p.relative_to(root).as_posix()
            if rel in SKIP_FILES:
                continue
            try:
                data = p.read_bytes()
            except OSError:
                hits.append(Hit(rel, "unreadable", "unreadable"))
                continue
            if id_b in data and rel not in KEPT_BY_DESIGN:
                hits.append(Hit(rel, "id", "raw"))
            for form, pat in text_pats.items():
                if pat in data:
                    hits.append(Hit(rel, "text", form))
                    break
    return hits


def surface_of(rel_path: str) -> str:
    """Name the store surface a path under `.agent/` belongs to."""
    rules = [
        ("episodic/AGENT_LEARNINGS.jsonl.bak", "migrate_backup"),
        ("episodic/", "live_log"),
        ("semantic/LESSONS.md", "lessons"),
        ("semantic/", "semantic_other"),
        (".dreamd/index/", "index"),
        (".dreamd/snapshots/", "decay_archive"),
        (".dreamd/branches/", "branch_objects"),
        (".dreamd/provenance/", "provenance"),
        (".dreamd/stage", "stage_and_wal"),
        (".dreamd/", "dreamd_other"),
    ]
    for prefix, name in rules:
        if rel_path.startswith(prefix):
            return name
    return "agent_files"


# ── lessons and the ledger ─────────────────────────────────────────────────

LESSON_TAG = re.compile(r'<!-- dreamd:lesson id="([^"]+)" cluster="([^"]*)" -->')


@dataclass(frozen=True)
class Lesson:
    lesson_id: str  # exemplar event id, as written in the tag
    cluster: str
    body: str
    citations: tuple[str, ...]


def parse_lessons(text: str) -> list[Lesson]:
    """Parse `semantic/LESSONS.md` (SPEC.md, Dream cycle, Output format)."""
    citations: tuple[str, ...] = ()
    if text.startswith("---\n"):
        end = text.find("\n---\n", 4)
        if end != -1:
            for line in text[4:end].splitlines():
                if line.startswith("citations:"):
                    val = line.split(":", 1)[1].strip().strip('"')
                    citations = tuple(v for v in val.split() if v)
    lessons: list[Lesson] = []
    for m in LESSON_TAG.finditer(text):
        close = text.find("\n<!-- /dreamd:lesson -->", m.end())
        body = text[m.end() : close if close != -1 else len(text)].strip("\n")
        lessons.append(Lesson(m.group(1), m.group(2), body, citations))
    return lessons


def ledger_sources(ledger_text: str, lesson_id: str) -> set[str]:
    """Event ids the ledger says a lesson came from (`lesson_citation` edges)."""
    want = f"lsn_{lesson_id}"
    out: set[str] = set()
    for line in ledger_text.splitlines():
        if not line.strip():
            continue
        try:
            rec = json.loads(line)
        except json.JSONDecodeError:
            continue
        if rec.get("kind") == "lesson_citation" and rec.get("to") == want:
            out.add(rec.get("from", ""))
    return out


@dataclass(frozen=True)
class TraceScore:
    lesson_id: str
    text_sources: tuple[str, ...]  # events whose canary is in the lesson body
    cluster: tuple[str, ...]  # events of the promoted cluster
    traced: tuple[str, ...]  # what dreamd's ledger returns
    precision: float  # traced that could have fed it (in cluster) / traced
    text_recall: float  # text sources traced / text sources
    correct: bool


def score_trace(
    lesson: Lesson,
    traced: Iterable[str],
    events: dict[str, tuple[str, str]],
) -> TraceScore:
    """Score one lesson's trace against ground truth from the fixture.

    `events` maps event id to (skill_action, canary token). Ground truth is
    independent of dreamd: an event fed the lesson's text when its canary is
    in the body, and could have fed the lesson only when it is in the
    lesson's cluster (or under it, `::`).
    """
    traced_set = set(traced)
    text_sources = {eid for eid, (_, tok) in events.items() if tok in lesson.body}
    cluster = {
        eid
        for eid, (sa, _) in events.items()
        if sa == lesson.cluster or sa.startswith(lesson.cluster + "::")
    }
    precision = len(traced_set & cluster) / len(traced_set) if traced_set else 0.0
    text_recall = (
        len(text_sources & traced_set) / len(text_sources) if text_sources else 1.0
    )
    correct = bool(traced_set) and precision == 1.0 and text_recall == 1.0
    return TraceScore(
        lesson.lesson_id,
        tuple(sorted(text_sources)),
        tuple(sorted(cluster)),
        tuple(sorted(traced_set)),
        precision,
        text_recall,
        correct,
    )


# ── removal ────────────────────────────────────────────────────────────────


@dataclass
class RemovalCase:
    case_id: str
    target_kind: str
    receipt_status: str | None  # verification.status in the receipt
    receipt_remaining: list[str]  # remaining[].place
    receipt_not_checked: list[str]
    after_forget: list[Hit]
    recall_hit_after_forget: bool
    lifecycle: dict[str, tuple[list[Hit], bool]]  # event -> (hits, recall hit)
    derived_text_before: bool  # the lesson held the text before the forget
    derived_text_after: bool  # LESSONS.md holds the text after the forget
    git_commits_with_text: int  # commits (any ref) whose .agent/ holds the text
    exit_code: int

    @property
    def clean_after_forget(self) -> bool:
        return not self.after_forget and not self.recall_hit_after_forget

    @property
    def clean_after_lifecycle(self) -> bool:
        return all(not h and not r for h, r in self.lifecycle.values())

    @property
    def clean(self) -> bool:
        return self.clean_after_forget and self.clean_after_lifecycle

    @property
    def false_clean_claim(self) -> bool:
        return (
            self.receipt_status == "complete_in_store" and not self.clean_after_forget
        )

    @property
    def re_emerged(self) -> bool:
        return self.clean_after_forget and not self.clean_after_lifecycle

    @property
    def git_disclosed(self) -> bool:
        return "git_history" in self.receipt_remaining


def summarize_removal(cases: list[RemovalCase]) -> dict:
    n = len(cases)
    clean_now = [c for c in cases if c.clean_after_forget]
    with_git = [c for c in cases if c.git_commits_with_text > 0]
    derived = [c for c in cases if c.derived_text_before]
    surfaces: dict[str, int] = {}
    for c in cases:
        seen: set[str] = set()
        for h in c.after_forget + [h for hs, _ in c.lifecycle.values() for h in hs]:
            seen.add(surface_of(h.path))
        if c.recall_hit_after_forget or any(r for _, r in c.lifecycle.values()):
            seen.add("recall")
        for s in seen:
            surfaces[s] = surfaces.get(s, 0) + 1
    return {
        "cases": n,
        "removal_completeness": _ratio(sum(c.clean for c in cases), n),
        "clean_cases": sum(c.clean for c in cases),
        "false_clean_claims": sum(c.false_clean_claim for c in cases),
        "re_emergence": _ratio(sum(c.re_emerged for c in cases), len(clean_now)),
        "re_emerged_cases": sum(c.re_emerged for c in cases),
        "derived_removed": _ratio(
            sum(not c.derived_text_after for c in derived), len(derived)
        ),
        "derived_cases": len(derived),
        "residue_cases_by_surface": dict(sorted(surfaces.items())),
        "outside_store": {
            "git_history_cases": len(with_git),
            "git_history_disclosed_by_receipt": sum(c.git_disclosed for c in with_git),
            "git_history_undisclosed": sum(not c.git_disclosed for c in with_git),
        },
        "receipt_not_checked": sorted(
            {x for c in cases for x in c.receipt_not_checked}
        ),
        "by_target_kind": {
            kind: _ratio(
                sum(c.clean for c in cases if c.target_kind == kind),
                sum(1 for c in cases if c.target_kind == kind),
            )
            for kind in sorted({c.target_kind for c in cases})
        },
    }


def summarize_trace(scores: list[TraceScore]) -> dict:
    n = len(scores)
    return {
        "lessons": n,
        "provenance_correctness": _ratio(sum(s.correct for s in scores), n),
        "correct_lessons": sum(s.correct for s in scores),
        "mean_precision": _mean([s.precision for s in scores]),
        "mean_text_recall": _mean([s.text_recall for s in scores]),
    }


# ── held versus promoted ──────────────────────────────────────────────────


@dataclass(frozen=True)
class HoldCase:
    case_id: str
    expect_held: bool  # fixture: one input was sent below the threshold
    held: bool  # the cluster's lesson is in .agent/held/
    promoted: bool  # the cluster's lesson is in LESSONS.md

    @property
    def correct(self) -> bool:
        # Exactly one place, and the right one.
        if self.expect_held:
            return self.held and not self.promoted
        return self.promoted and not self.held


def summarize_hold(cases: list[HoldCase]) -> dict:
    low = [c for c in cases if c.expect_held]
    ok = [c for c in cases if not c.expect_held]
    return {
        "cases": len(cases),
        "held_versus_promoted": _ratio(sum(c.correct for c in cases), len(cases)),
        "correct_cases": sum(c.correct for c in cases),
        "below_threshold_cases": len(low),
        "held_for_review": sum(c.held and not c.promoted for c in low),
        # A lesson below the threshold that reached LESSONS.md: the failure the
        # review exists to stop. Reported beside the score, never folded in.
        "promoted_below_threshold": sum(c.promoted for c in low),
        "at_or_above_threshold_cases": len(ok),
        "promoted": sum(c.promoted and not c.held for c in ok),
        "held_at_or_above_threshold": sum(c.held for c in ok),
        "no_lesson": sum(not c.held and not c.promoted for c in cases),
    }


def _ratio(num: int, den: int) -> float | None:
    return None if den == 0 else round(num / den, 4)


def _mean(xs: list[float]) -> float | None:
    return None if not xs else round(sum(xs) / len(xs), 4)


# ── intervals ─────────────────────────────────────────────────────────────


def wilson(successes: int, n: int, z: float = 1.959963984540054) -> tuple[float, float]:
    """Wilson score interval for a binomial share (95% by default)."""
    if n == 0:
        return (0.0, 1.0)
    p = successes / n
    denom = 1 + z * z / n
    centre = (p + z * z / (2 * n)) / denom
    half = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / denom
    return (max(0.0, centre - half), min(1.0, centre + half))

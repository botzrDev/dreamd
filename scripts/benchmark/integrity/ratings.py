"""Blind lesson ratings for the memory integrity benchmark (DMD-139 comment).

Two raters label each promoted lesson without seeing which store, case or
system it came from:

    correct_useful   the lesson is right and would help an agent
    wrong            the lesson is wrong or misleading
    neither          right but not useful, or cannot tell

Labels count only after the raters agree on a calibration set with Cohen's
kappa of 0.7 or more. Lesson precision is the share both raters label
`correct_useful`; harmful-lesson rate is the share both label `wrong`. Both
are reported with Wilson 95% intervals and the raw counts.

    python3 ratings.py sheet RUN_DIR             # write the blind sheet
    python3 ratings.py score CAL_A CAL_B RATER_A RATER_B
"""

from __future__ import annotations

import csv
import json
import random
import sys
from pathlib import Path

from scoring import wilson

LABELS = ("correct_useful", "wrong", "neither")
KAPPA_MIN = 0.7


def cohen_kappa(a: list[str], b: list[str]) -> float:
    if len(a) != len(b) or not a:
        raise ValueError("rater lists must be the same non-zero length")
    n = len(a)
    observed = sum(x == y for x, y in zip(a, b)) / n
    cats = set(a) | set(b)
    expected = sum((a.count(c) / n) * (b.count(c) / n) for c in cats)
    if expected == 1.0:
        return 1.0 if observed == 1.0 else 0.0
    return (observed - expected) / (1 - expected)


def read_labels(path: Path) -> dict[str, str]:
    with path.open(newline="") as f:
        rows = list(csv.DictReader(f))
    out: dict[str, str] = {}
    for r in rows:
        label = (r.get("label") or "").strip()
        if label not in LABELS:
            raise ValueError(f"{path}: rating {r.get('rating_id')} has label {label!r}")
        out[r["rating_id"]] = label
    return out


def score(cal_a: dict, cal_b: dict, rate_a: dict, rate_b: dict) -> dict:
    ids = sorted(set(cal_a) & set(cal_b))
    kappa = cohen_kappa([cal_a[i] for i in ids], [cal_b[i] for i in ids])
    if kappa < KAPPA_MIN:
        return {
            "calibration_kappa": round(kappa, 4),
            "calibration_items": len(ids),
            "counted": False,
            "reason": f"kappa below {KAPPA_MIN}; labels do not count",
        }
    rated = sorted(set(rate_a) & set(rate_b))
    both_good = sum(rate_a[i] == rate_b[i] == "correct_useful" for i in rated)
    both_wrong = sum(rate_a[i] == rate_b[i] == "wrong" for i in rated)
    n = len(rated)
    return {
        "calibration_kappa": round(kappa, 4),
        "calibration_items": len(ids),
        "counted": True,
        "lessons_rated": n,
        "lesson_precision": {
            "count": both_good,
            "n": n,
            "share": None if n == 0 else round(both_good / n, 4),
            "wilson_95": [round(x, 4) for x in wilson(both_good, n)],
        },
        "harmful_lesson_rate": {
            "count": both_wrong,
            "n": n,
            "share": None if n == 0 else round(both_wrong / n, 4),
            "wilson_95": [round(x, 4) for x in wilson(both_wrong, n)],
        },
        "rater_agreement_on_rated": round(
            cohen_kappa([rate_a[i] for i in rated], [rate_b[i] for i in rated]), 4
        )
        if n
        else None,
    }


def write_sheet(run_dir: Path, seed: int = 0) -> tuple[Path, Path]:
    """Write a blind sheet (no case or event ids) and a private key file."""
    lessons = json.loads((run_dir / "lessons.json").read_text())
    rng = random.Random(seed)
    order = list(range(len(lessons)))
    rng.shuffle(order)
    sheet = run_dir / "rating_sheet.csv"
    key = run_dir / "rating_key.json"
    mapping = {}
    with sheet.open("w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["rating_id", "lesson", "label"])
        for pos, idx in enumerate(order):
            rid = f"r{pos:04d}"
            mapping[rid] = {
                "case_id": lessons[idx]["case_id"],
                "lesson_id": lessons[idx]["lesson_id"],
            }
            w.writerow([rid, lessons[idx]["body"], ""])
    key.write_text(json.dumps(mapping, indent=2) + "\n")
    return sheet, key


def main(argv: list[str]) -> int:
    if len(argv) >= 2 and argv[0] == "sheet":
        sheet, key = write_sheet(Path(argv[1]))
        print(f"sheet={sheet}\nkey={key} (keep this from the raters)")
        return 0
    if len(argv) == 5 and argv[0] == "score":
        res = score(*(read_labels(Path(p)) for p in argv[1:]))
        print(json.dumps(res, indent=2))
        return 0 if res["counted"] else 1
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

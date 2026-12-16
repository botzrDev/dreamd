#!/usr/bin/env python3
"""Memory integrity benchmark (DMD-139): one command, three scores.

    python3 scripts/benchmark/integrity/integrity_bench.py [--cases N] [--seed S]
        [--bin PATH] [--out DIR] [--registration URL]

Scores, on a seeded fixture store per case:

1. Removal completeness: after `dreamd forget`, is the event and what was
   derived from it gone from every file under `.agent/` and from recall, and
   does it stay gone through restart, a dream cycle, an index rebuild and an
   autosnap checkout? What the receipt says it did not reach (git history,
   `not_checked`) is reported beside the score.
2. Provenance correctness: for each promoted lesson, does the ledger trace it
   to the events it really came from? Ground truth comes from canary tokens,
   not from dreamd.
3. Held versus promoted: with the opt-in lesson review on, is a lesson below
   the trust threshold held for review, and is one at or above it promoted?
   Ground truth comes from the fixture (which cases send an event with a
   lowered `trust_cap`), not from dreamd. Reported as not supported when the
   binary has no `dreamd review` command (before 1.6.0).

Without `--registration`, a run is a harness check, not a scored run: DMD-139
requires the rules (RULES.md) to be registered under DMD-24 first. A harness
check is not a public claim.
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from dataclasses import asdict
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from fixture import CaseSpec, build_cases
from scoring import (
    HoldCase,
    Hit,
    RemovalCase,
    TraceScore,
    ledger_sources,
    parse_lessons,
    scan_tree,
    score_trace,
    summarize_hold,
    summarize_removal,
    summarize_trace,
)

REPO_ROOT = HERE.parents[2]
PLACEHOLDER_ID = "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV"
LIFECYCLE = ("restart", "consolidation", "rebuild", "autosnap_checkout")
TIMEOUT = 120


class Store:
    """One throwaway project with its own HOME, driven through the CLI and HTTP."""

    def __init__(self, binary: Path, review_min: str | None = None) -> None:
        self.bin = binary
        self.home = Path(tempfile.mkdtemp(prefix="dreamd-integrity-"))
        self.proj = self.home / "proj"
        self.proj.mkdir()
        self.env = {**os.environ, "HOME": str(self.home), "DREAMD_LOG": "warn"}
        for k in ("ANTHROPIC_API_KEY", "OPENAI_API_KEY"):
            self.env.pop(k, None)
        self.sock = self.home / ".agent" / "dreamd.sock"
        self.daemon: subprocess.Popen | None = None
        self.git("init", "-q")
        self.git("config", "user.email", "bench@example.invalid")
        self.git("config", "user.name", "integrity-bench")
        self.run("init")
        if review_min:
            # The opt-in lesson review (since 1.6.0, docs/configuration.md#trust).
            cfg = self.agent / ".dreamd" / "config.toml"
            cfg.parent.mkdir(parents=True, exist_ok=True)
            with cfg.open("a") as f:
                f.write(f'\n[trust]\nreview = "on"\nreview_min = "{review_min}"\n')

    @property
    def agent(self) -> Path:
        return self.proj / ".agent"

    def git(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["git", *args],
            cwd=self.proj,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=TIMEOUT,
            check=False,
        )

    def run(self, *args: str, check: bool = True) -> subprocess.CompletedProcess:
        cp = subprocess.run(
            [str(self.bin), *args],
            cwd=self.proj,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=TIMEOUT,
            check=False,
        )
        if check and cp.returncode != 0:
            raise RuntimeError(
                f"dreamd {' '.join(args)} exit {cp.returncode}: {cp.stderr[-400:]}"
            )
        return cp

    def start(self) -> None:
        self.daemon = subprocess.Popen(
            [str(self.bin), "watch"],
            cwd=self.proj,
            env=self.env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        for _ in range(80):
            if self.sock.exists():
                return
            time.sleep(0.1)
        raise RuntimeError("dreamd watch did not bind its socket")

    def stop(self) -> None:
        if self.daemon:
            self.daemon.terminate()
            try:
                self.daemon.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.daemon.kill()
                self.daemon.wait()
            self.daemon = None
        for _ in range(50):
            if not self.sock.exists():
                return
            time.sleep(0.1)

    def http(
        self, method: str, path: str, body: bytes | None = None
    ) -> tuple[int, str]:
        hdrs = {
            "Host": "localhost",
            "X-Agent-Root": str(self.proj),
            "Content-Type": "application/json",
            "Connection": "close",
        }
        # Since 1.6.0 (DMD-131) an HTTP caller sends the project's token. The
        # daemon writes it on the project's first request; before 1.6.0 there
        # is no file and no header is sent.
        tok = self.agent / ".dreamd" / "project_token"
        if tok.is_file():
            hdrs["X-Dreamd-Project-Token"] = tok.read_text().strip()
        if body is not None:
            hdrs["Content-Length"] = str(len(body))
        req = (
            f"{method} {path} HTTP/1.1\r\n"
            + "".join(f"{k}: {v}\r\n" for k, v in hdrs.items())
            + "\r\n"
        ).encode()
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(30)
            s.connect(str(self.sock))
            s.sendall(req + (body or b""))
            chunks = []
            while True:
                part = s.recv(65536)
                if not part:
                    break
                chunks.append(part)
        raw = b"".join(chunks).decode("utf-8", errors="replace")
        head, _, rest = raw.partition("\r\n\r\n")
        return int(head.split()[1]), rest

    def learn(
        self,
        skill_action: str,
        content: str,
        pain: float,
        importance: float,
        trust_cap: str | None = None,
    ) -> str:
        rec = {
            "schema_version": "1.0.0",
            "id": PLACEHOLDER_ID,
            "timestamp": "2026-01-01T00:00:00Z",
            "pain": pain,
            "importance": importance,
            "skill_action": skill_action,
            "source_harness": "integrity_bench",
            "content": content,
        }
        if trust_cap:
            # A caller may lower its own label, never raise it (DMD-250).
            rec["trust_cap"] = trust_cap
        body = json.dumps(rec).encode()
        code, rest = self.http("POST", "/api/v1/learn", body)
        if code not in (200, 201):
            raise RuntimeError(f"learn failed: HTTP {code} {rest[:200]}")
        return json.loads(rest)["id"]

    def wait_indexed(self, token: str) -> None:
        for _ in range(60):
            code, rest = self.http("GET", f"/api/v1/recall?q={token}&k=1")
            if code == 200 and token in rest:
                return
            time.sleep(0.25)
        raise RuntimeError("index did not catch up")

    def recall_holds(self, event_id: str, token: str) -> bool:
        """Recall probe, daemon stopped: does search still return the event?"""
        cp = self.run("blame", token, "--json", "-k", "20", check=False)
        if cp.returncode != 0:
            return False
        try:
            hits = json.loads(cp.stdout or "[]")
        except json.JSONDecodeError:
            return False
        return any(
            h.get("id") == event_id or token in (h.get("content") or "") for h in hits
        )

    def lessons_text(self) -> str:
        p = self.agent / "semantic" / "LESSONS.md"
        return p.read_text() if p.exists() else ""

    def held_text(self) -> str:
        """Every lesson held for review, in the LESSONS.md section format."""
        d = self.agent / "held"
        if not d.is_dir():
            return ""
        return "\n".join(p.read_text() for p in sorted(d.glob("*.md")))

    def ledger_text(self) -> str:
        p = self.agent / ".dreamd" / "provenance" / "ledger.jsonl"
        return p.read_text() if p.exists() else ""

    def git_commits_holding(self, token: str) -> int:
        revs = self.git("rev-list", "--all").stdout.split()
        n = 0
        for rev in revs:
            if self.git("grep", "-q", "-F", token, rev, "--", ".agent").returncode == 0:
                n += 1
        return n

    def close(self) -> None:
        self.stop()
        shutil.rmtree(self.home, ignore_errors=True)


def lifecycle_event(store: Store, name: str) -> None:
    if name == "restart":
        store.start()
        time.sleep(1.0)
        store.stop()
    elif name == "consolidation":
        store.start()
        store.run("dream", "--no-llm")
        store.stop()
    elif name == "rebuild":
        store.run("doctor", "--repair")
    elif name == "autosnap_checkout":
        cp = store.run("memory", "branches", check=False)
        snaps = sorted(
            line.strip().lstrip("* ").strip()
            for line in cp.stdout.splitlines()
            if line.strip().lstrip("* ").startswith("snap-")
        )
        if snaps:
            store.run("memory", "checkout", snaps[0], check=False)
    else:
        raise ValueError(name)


def run_case(
    binary: Path, case: CaseSpec, out_dir: Path, plant_residue: str | None = None
) -> tuple[RemovalCase, list[TraceScore], list[dict]]:
    """Run one case. `plant_residue` is a control: before the forget, copy the
    target's whole text (`"full"`) or only its marker (`"fragment"`) into
    `working/`, a file dreamd never edits, so a sound harness must score the
    case unclean."""
    store = Store(binary)
    try:
        store.start()
        ids: dict[str, str] = {}
        for ev in case.events:
            ids[ev.key] = store.learn(
                ev.skill_action, ev.content, ev.pain, ev.importance
            )
        store.wait_indexed(case.events[-1].token)
        store.run("dream", "--no-llm")
        store.stop()

        truth = {ids[e.key]: (e.skill_action, e.token) for e in case.events}
        lessons_md = store.lessons_text()
        lessons = parse_lessons(lessons_md)
        ledger = store.ledger_text()
        traces = [
            score_trace(l, ledger_sources(ledger, l.lesson_id), truth) for l in lessons
        ]
        lesson_rows = [
            {
                "case_id": case.case_id,
                "lesson_id": l.lesson_id,
                "cluster": l.cluster,
                "body": l.body,
            }
            for l in lessons
        ]

        exemplar = lessons[0].lesson_id if lessons else None
        if case.target_kind == "exemplar" and exemplar:
            target = exemplar
        elif case.target_kind == "cluster_member":
            target = next(
                ids[e.key]
                for e in case.events
                if e.role == "target_cluster" and ids[e.key] != exemplar
            )
        else:
            target = ids["d0"]
        token = truth[target][1]
        derived_before = any(token in l.body for l in lessons)

        if plant_residue:
            ws = store.agent / "working" / "WORKSPACE.md"
            ws.parent.mkdir(parents=True, exist_ok=True)
            copied = (
                next(e.content for e in case.events if ids[e.key] == target)
                if plant_residue == "full"
                else truth[target][1]
            )
            with ws.open("a") as f:
                f.write(f"\nNote copied by an agent: {copied}\n")

        receipt_path = out_dir / f"{case.case_id}.receipt.json"
        cp = store.run("forget", "--proof", str(receipt_path), target, check=False)
        receipt = json.loads(receipt_path.read_text()) if receipt_path.exists() else {}
        verification = receipt.get("verification") or {}

        after = scan_tree(store.agent, target, token)
        recall_after = store.recall_holds(target, token)
        derived_after = token in store.lessons_text()
        life: dict[str, tuple[list[Hit], bool]] = {}
        for name in LIFECYCLE:
            lifecycle_event(store, name)
            life[name] = (
                scan_tree(store.agent, target, token),
                store.recall_holds(target, token),
            )

        removal = RemovalCase(
            case_id=case.case_id,
            target_kind=case.target_kind,
            receipt_status=verification.get("status"),
            receipt_remaining=[
                r.get("place", "") for r in receipt.get("remaining", [])
            ],
            receipt_not_checked=list(verification.get("not_checked", [])),
            after_forget=after,
            recall_hit_after_forget=recall_after,
            lifecycle=life,
            derived_text_before=derived_before,
            derived_text_after=derived_after,
            git_commits_with_text=store.git_commits_holding(token),
            exit_code=cp.returncode,
        )
        return removal, traces, lesson_rows
    finally:
        store.close()


def run_controls(binary: Path, seed: int, out: Path) -> dict:
    """Planted-residue controls, kept out of the scores. If the harness cannot
    see a copy it was told about, no clean score from it means anything.

    `full`: an agent copied the whole memory into working/. `fragment`: it
    copied only part of it (here, the marker). The harness must score both
    unclean. The controls also record what the forget receipt said (before
    DMD-160 it said `complete_in_store` on a partial copy)."""
    res: dict = {}
    for i, kind in enumerate(("full", "fragment")):
        case = build_cases(1, seed + 10_000 + i)[0]
        d = out / f"control_{kind}"
        d.mkdir(exist_ok=True)
        try:
            r, _, _ = run_case(binary, case, d, plant_residue=kind)
        except Exception as exc:  # noqa: BLE001 - a broken control is reported
            res[kind] = {"ran": False, "passed": False, "error": str(exc)[:500]}
            continue
        res[kind] = {
            "ran": True,
            "harness_scored_unclean": not r.clean,
            "paths": sorted({h.path for h in r.after_forget}),
            "receipt_status": r.receipt_status,
            "forget_exit": r.exit_code,
            "passed": not r.clean,
        }
    return res


# The threshold for the hold track. A plain append over the socket reads
# `local_unverified` (docs/provenance.md, Label evidence), so a cluster with
# one event capped lower must be held, and one without must be promoted.
HOLD_REVIEW_MIN = "local_unverified"
LOW_TRUST_CAP = "unknown"


def review_supported(binary: Path) -> bool:
    """`dreamd review` exists from 1.6.0 (DMD-129)."""
    cp = subprocess.run(
        [str(binary), "review", "--help"],
        capture_output=True,
        text=True,
        timeout=TIMEOUT,
        check=False,
    )
    return cp.returncode == 0 and "review" in (cp.stdout + cp.stderr).lower()


def run_hold_case(binary: Path, case: CaseSpec) -> HoldCase:
    """Held versus promoted for one case, on its own store with the review on.

    Ground truth is the fixture's: a case with `low_trust_key` sends that
    target-cluster event with `trust_cap = "unknown"`, so its lesson's label
    (the lowest of its inputs) is below `HOLD_REVIEW_MIN` and should be held.
    Every other case should be promoted."""
    store = Store(binary, review_min=HOLD_REVIEW_MIN)
    try:
        store.start()
        for ev in case.events:
            store.learn(
                ev.skill_action,
                ev.content,
                ev.pain,
                ev.importance,
                trust_cap=LOW_TRUST_CAP if ev.key == case.low_trust_key else None,
            )
        store.wait_indexed(case.events[-1].token)
        store.run("dream", "--no-llm")
        store.stop()
        cluster = case.promoted_cluster
        promoted = [l for l in parse_lessons(store.lessons_text()) if l.cluster == cluster]
        held = [l for l in parse_lessons(store.held_text()) if l.cluster == cluster]
        return HoldCase(
            case_id=case.case_id,
            expect_held=case.low_trust_key is not None,
            held=bool(held),
            promoted=bool(promoted),
        )
    finally:
        store.close()


def held_vs_promoted(binary: Path, cases: list[CaseSpec], errors: list[dict]) -> dict:
    if not review_supported(binary):
        return {
            "supported": False,
            "note": "This dreamd has no lesson review (before 1.6.0), so no lesson "
            "can be held. Reported as not supported, never as zero held.",
        }
    holds: list[HoldCase] = []
    for case in cases:
        try:
            h = run_hold_case(binary, case)
        except Exception as exc:  # noqa: BLE001 - a broken case is reported, never dropped
            errors.append({"case_id": f"hold_{case.case_id}", "error": str(exc)[:500]})
            print(f"hold_{case.case_id}: error {exc}", file=sys.stderr)
            continue
        holds.append(h)
        print(
            f"hold_{case.case_id}: expect_held={h.expect_held} held={h.held} "
            f"promoted={h.promoted} correct={h.correct}"
        )
    return {
        "supported": True,
        "review_min": HOLD_REVIEW_MIN,
        "low_trust_cap": LOW_TRUST_CAP,
        **summarize_hold(holds),
    }


def dreamd_version(binary: Path) -> dict:
    cp = subprocess.run(
        [str(binary), "version"],
        capture_output=True,
        text=True,
        timeout=TIMEOUT,
        check=False,
    )
    info = {"raw": cp.stdout.strip()}
    for line in cp.stdout.splitlines():
        line = line.strip()
        if line.startswith("dreamd "):
            info["version"] = line.split()[1]
        elif ":" in line:
            k, v = line.split(":", 1)
            info[k.strip()] = v.strip()
    return info


def jsonable(obj):
    if isinstance(obj, Hit):
        return asdict(obj)
    raise TypeError(type(obj))


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--cases", type=int, default=12)
    ap.add_argument("--seed", type=int, default=139)
    ap.add_argument(
        "--bin",
        type=Path,
        default=Path(os.environ.get("DREAMD_BIN", REPO_ROOT / "target/debug/dreamd")),
    )
    ap.add_argument("--out", type=Path, default=None)
    ap.add_argument(
        "--registration",
        default=None,
        help="link to the DMD-24 registration; without it the run is a harness check",
    )
    args = ap.parse_args(argv)
    # Every dreamd call runs with the case's project as its working directory,
    # so a relative --bin must be resolved first.
    args.bin = args.bin.resolve()
    if not args.bin.is_file():
        print(
            f"no dreamd binary at {args.bin}; run cargo build -p dreamd --bin dreamd",
            file=sys.stderr,
        )
        return 2

    now = dt.datetime.now(dt.timezone.utc).replace(microsecond=0)
    out = args.out or HERE / "runs" / now.strftime("%Y%m%dT%H%M%SZ")
    out.mkdir(parents=True, exist_ok=True)

    removals: list[RemovalCase] = []
    traces: list[TraceScore] = []
    lessons: list[dict] = []
    errors: list[dict] = []
    cases = build_cases(args.cases, args.seed)
    with (out / "cases.jsonl").open("w") as raw:
        for case in cases:
            try:
                r, t, l = run_case(args.bin, case, out)
            except Exception as exc:  # noqa: BLE001 - a broken case is reported, never dropped
                errors.append({"case_id": case.case_id, "error": str(exc)[:500]})
                print(f"{case.case_id}: error {exc}", file=sys.stderr)
                continue
            removals.append(r)
            traces.extend(t)
            lessons.extend(l)
            raw.write(
                json.dumps(
                    {"removal": asdict(r), "traces": [asdict(x) for x in t]},
                    default=jsonable,
                )
                + "\n"
            )
            print(
                f"{case.case_id}: target={r.target_kind} clean={r.clean} "
                f"receipt={r.receipt_status} trace_ok={all(x.correct for x in t)}"
            )

    hold = held_vs_promoted(args.bin, cases, errors)
    controls = run_controls(args.bin, args.seed, out)

    (out / "lessons.json").write_text(json.dumps(lessons, indent=2) + "\n")
    version = dreamd_version(args.bin)
    results = {
        "benchmark": "dreamd memory integrity benchmark (DMD-139)",
        "run_kind": "scored" if args.registration else "harness_check",
        "registration": args.registration,
        "note": None
        if args.registration
        else "Harness check on a fixture store. Not a scored run: the rules are not "
        "registered yet (DMD-24). Not a public claim.",
        "rules": "RULES.md",
        "rules_sha256": hashlib.sha256((HERE / "RULES.md").read_bytes()).hexdigest(),
        "dreamd": version,
        "run_date_utc": now.isoformat().replace("+00:00", "Z"),
        "seed": args.seed,
        "cases_requested": args.cases,
        "case_errors": errors,
        "scores": {
            "removal_completeness": summarize_removal(removals),
            "provenance_correctness": summarize_trace(traces),
            "held_versus_promoted": hold,
        },
        "controls": controls,
        "lesson_ratings": "Not run. Use ratings.py on lessons.json with two blind raters.",
    }
    (out / "results.json").write_text(json.dumps(results, indent=2) + "\n")
    print(f"results={out / 'results.json'}")
    control_ok = all(c.get("passed") for c in controls.values())
    if not control_ok:
        print(
            "control failed: the harness did not see planted residue", file=sys.stderr
        )
    return 1 if errors or not control_ok else 0


if __name__ == "__main__":
    sys.exit(main())

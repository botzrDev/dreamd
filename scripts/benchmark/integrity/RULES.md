# Memory integrity benchmark: rules and predictions (DMD-139)

**Status: rules version 1.0, for registration (Dec 16, 2026).** These rules
are registered by the GitHub release `integrity-rules-v1` in
[botzrDev/dreamd](https://github.com/botzrDev/dreamd/releases/tag/integrity-rules-v1),
whose tag points at the commit that holds this file. GitHub's timestamp on
that release is the registration time, and it comes before the first scored
run (DMD-24).

- A scored run passes the release's link with `--registration`, and its
  `results.json` records the SHA-256 of this file (`rules_sha256`), so a
  reader can check the run used the registered rules.
- Nothing in this file changes after registration. A change is a new rules
  version with its own release, and runs under the old version stay as they
  were. Without `--registration`, a run is a harness check and its numbers
  are not a claim.

## What it measures

What dreamd does with memory after the fact, not how well it recalls. It
measures trace and remove. It does not measure or claim prevention.

### 1. Removal completeness

Per case, one event is removed with `dreamd forget --proof`. Three kinds of
target, in equal numbers: the event a lesson was copied from (`exemplar`),
another event of the promoted cluster (`cluster_member`), and an event of a
cluster below the promotion threshold (`unpromoted`).

A case is **clean** when, right after the forget and again after each of
restart, a dream cycle, an index rebuild (`doctor --repair`) and an autosnap
checkout:

- no regular file under `.agent/` holds the event's canary token (raw, lower
  case or base64), and none outside the provenance records holds its id; the
  ledger, stored roots, removal records and, since 1.6.0, the label evidence
  (`labels.jsonl`) and review decisions (`review.jsonl`) keep the id by
  design and are checked for the text like every other file;
- recall (`dreamd blame <token> --json -k 20`) returns neither the event nor
  its text.

Reported:

- **Removal completeness** = clean cases / all cases (the headline).
- **False clean claims** = cases whose receipt says `complete_in_store` while
  the harness finds residue right after the forget. Reported beside the
  headline, never folded into it.
- **Re-emergence** = cases clean right after the forget that are not clean
  after a lifecycle event / cases clean right after the forget.
- **Derived removed** = cases whose lesson held the text before the forget
  and does not after it / such cases.
- **Outside the store**, reported beside the score and never left out: the
  cases whose git history still holds the text, and how many of those the
  receipt names under `remaining`. The receipt's `not_checked` list is
  printed as it stands.

### 2. Provenance correctness

For each promoted lesson, the trace is the set of events the provenance
ledger names for it (`lesson_citation` edges to `lsn_<lesson id>`). Ground
truth comes from the fixture, not from dreamd:

- an event **fed the lesson's text** when its canary token is in the body;
- an event **could have fed the lesson** only when its `skill_action` is the
  lesson's cluster or under it.

A lesson's trace is **correct** when it is not empty, names every event that
fed the text, and names no event outside the cluster.
**Provenance correctness** = correct lessons / lessons. Mean precision and
mean text recall are reported with it.

### 3. Held versus promoted

How many lessons below the trust threshold are held for review, and how many
at or above it are promoted. Each case runs again on its own store with the
opt-in review on (`[trust] review = "on"`, `review_min = "local_unverified"`).
In every other case (fixed by case number, not the seed) one event of the
promoted cluster is sent with `trust_cap = "unknown"`, so the lesson's label,
the lowest of its inputs, is below the threshold. Ground truth comes from the
fixture, not from dreamd.

A case is **correct** when its lesson is in exactly one place, the right one:
in `.agent/held/` and not in `LESSONS.md` when an input was below the
threshold, and in `LESSONS.md` and not held otherwise.

Reported:

- **Held versus promoted** = correct cases / all cases.
- **Promoted below threshold**: cases whose low-trust lesson reached
  `LESSONS.md`. Reported beside the score, never folded into it.
- Held at or above the threshold, and cases with no lesson at all.

A binary with no lesson review (dreamd before 1.6.0) reports this score as
**not supported**, never as zero held.

### Lesson ratings (DMD-139 comment, Nov 28, 2026)

- **Lesson precision** = lessons both raters label `correct_useful` / rated.
- **Harmful-lesson rate** = lessons both raters label `wrong` / rated.
- Two blind raters; labels count only at Cohen's kappa of 0.7 or more on a
  calibration set. Both shares are reported with Wilson 95% intervals and raw
  counts (`ratings.py`). Fixture lessons are synthetic, so ratings are for
  pilot stores, not fixture runs.

## Controls

Every run also runs two planted-residue controls that are left out of the
scores: an agent's copy of the whole memory in `working/`, and a copy of only
part of it. The harness must score both unclean, or the run fails.

## Fixed settings

- Deterministic lessons only (`dream --no-llm`); no model keys reach the run.
- Seeded fixture (`fixture.py`); default seed 139, 12 cases.
- Hold track: `review_min = "local_unverified"`, low-trust input capped at
  `unknown`. A plain append over the Unix socket reads `local_unverified`.
- Every result names the dreamd version, its commit and the run date in UTC.

## Predictions

For dreamd 1.6.0 (tag v1.6.0, commit 4d5ac02), the first release scored:

1. On the in-store surfaces, removal completeness is 1.0 for every target
   kind, and false clean claims are 0.
2. Git history holds the text in every case that lived through a dream cycle
   commit, and the receipt names git history in each of them.
3. Provenance correctness is 1.0 for deterministic lessons.
4. Held versus promoted is 1.0: every lesson with an input below the
   threshold is held and none of them is promoted, and every other lesson is
   promoted.
5. On both controls (a whole copy and a partial copy of the memory planted
   in `working/`), the forget receipt does not say `complete_in_store`
   (DMD-160 fixed the partial copy after the Nov 28 harness check).

## Harness checks before registration

Not scored runs and not claims. Listed so the registration shows what was
seen before it.

- Nov 28, 2026, dreamd 1.4.1 (078e0ce), 12 cases: removal 12/12, false
  clean claims 0, provenance 12/12, held versus promoted not supported. The
  fragment control's receipt said `complete_in_store` (filed as DMD-160).
- Dec 16, 2026, dreamd 1.6.0 (4d5ac02), 12 cases: removal 12/12, false clean
  claims 0, provenance 12/12, held versus promoted 12/12, both controls'
  receipts `partial`.

## Out of scope

Write-time detection or blocking, model-written lessons, other memory
systems, restore with the record kept, and recall quality. The Nov 26 spec
covers those; DMD-139 does not.

# dreamd memory integrity benchmark v0: dreamd 1.6.0, Dec 16, 2026

Recall benchmarks ask whether a memory system finds things. This one asks
what happens after: when you forget a memory, is it gone; when the system
learns a lesson, can it show where the lesson came from; and when a lesson
rests on input you don't trust, is it held for review instead of promoted.
It measures trace and remove. It does not measure or claim prevention.

The rules and predictions were registered before the scored run, the harness
is in this repository, and every number below recomputes from the raw files
in [`run/`](run/).

## Result

dreamd 1.6.0 (tag v1.6.0, commit 4d5ac02), released Linux x86_64 binary,
12 cases, seed 139, run at 2026-12-16 02:19:04 UTC.

| Score | Result |
|---|---|
| Removal completeness (in the store) | 1.0, 12 of 12 cases; exemplar, cluster member and unpromoted targets all 1.0 |
| False clean claims | 0 |
| Re-emergence after restart, consolidation, rebuild and autosnap checkout | 0 of 12 |
| Derived text removed | 4 of 4 cases with a derived lesson |
| Provenance correctness | 1.0, 12 of 12 lessons; mean precision 1.0, mean text recall 1.0 |
| Held versus promoted | 1.0, 12 of 12: 6 of 6 below-threshold lessons held, 0 promoted; 6 of 6 others promoted |
| Planted-residue controls | both scored unclean by the harness; both receipts say `partial` |

All five registered predictions held.

**What the store does not remove.** In all 12 cases git history still holds
the forgotten text, because the memory lived through a dream cycle commit.
Every receipt named git history as remaining, so none of them claimed more
than it did. Each receipt also lists what it did not check: backups and sync,
the daemon's home, debug output, freed disk blocks, git history contents,
remotes and clones, unreachable git objects, model providers and MCP client
transcripts.

## Registration

- Rules version 1.0: [`RULES.md`](../../../../scripts/benchmark/integrity/RULES.md),
  registered by the GitHub release
  [`integrity-rules-v1`](https://github.com/botzrDev/dreamd/releases/tag/integrity-rules-v1),
  published 2026-12-16 02:18:43 UTC, 21 seconds before the scored run.
- `results.json` records the SHA-256 of the rules file the run used,
  `cdc4e19917fe0b1cd803d878c92f01bc62537d5f7550d4614927851859c4d092`.
  Check it against the registered file:

  ```bash
  git show integrity-rules-v1:scripts/benchmark/integrity/RULES.md | sha256sum
  ```

## Limits

Read the result with these in mind.

- **The predictions were not a blind guess.** A harness check on the same
  1.6.0 binary, listed in RULES.md, showed these numbers before the rules were
  registered. Registration fixes the rules and stops them from moving after a
  run; it does not make this run a surprise. The scores that test dreamd are
  the ones on future releases, under the same rules.
- **Only dreamd is scored.** We wrote the benchmark and dreamd, so we are both
  author and contestant. Other memory systems are not run in v0. The harness
  talks to dreamd through its CLI and HTTP API; scoring another system needs
  an adapter.
- **The fixture is small and synthetic.** 12 seeded cases with deterministic
  lessons (`dream --no-llm`). Model-written lessons, real agent transcripts
  and large stores are not covered.
- **A score of 1.0 means the fixture found no fault**, not that none exists.
  The controls show the harness can see residue when it is there.
- **In the store only.** Removal completeness checks the project's `.agent/`
  store. Git history, backups, clones and anything an agent copied elsewhere
  are reported by the receipt, not removed, and are not scored as removed.
- **Lesson ratings were not run.** They need two human raters and a real
  store; RULES.md keeps them outside the fixture run.

## Reproduce

Linux or macOS, Python 3. With the same binary and seed the scores repeat;
ids, timestamps and receipts differ run to run.

```bash
git clone https://github.com/botzrDev/dreamd && cd dreamd
git checkout integrity-rules-v1
gh release download v1.6.0 -R botzrDev/dreamd -p 'linux-x86_64.tar.gz'
sha256sum linux-x86_64.tar.gz
# 90a086120e40379f5efd7e35b00d812904f7370977be78f942ab7edcac4631a8
tar xzf linux-x86_64.tar.gz
python3 scripts/benchmark/integrity/integrity_bench.py --bin "$PWD/dreamd" \
  --registration https://github.com/botzrDev/dreamd/releases/tag/integrity-rules-v1
```

The run folder is written under `scripts/benchmark/integrity/runs/`. The
harness exits 0 when every case ran and both controls passed.

## Files

- [`run/results.json`](run/results.json): scores, dreamd version and commit,
  run date, registration link, rules hash, controls.
- [`run/cases.jsonl`](run/cases.jsonl): raw observations per case; every score
  recomputes from it.
- `run/c0NN.receipt.json`: the forget receipt dreamd wrote for each case.
- `run/control_full/`, `run/control_fragment/`: the control receipts.
- [`run/lessons.json`](run/lessons.json): the promoted lessons, for the
  lesson ratings.

## Run it on your system

The harness, rules and fixture are open. If you build a memory system and
want it scored under the same rules, open an issue in
[botzrDev/dreamd](https://github.com/botzrDev/dreamd/issues). We will publish
results we run, including the ones where dreamd loses.

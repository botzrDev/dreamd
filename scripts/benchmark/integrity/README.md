# Memory integrity benchmark (DMD-139)

Measures what dreamd does with memory after the fact: is a forgotten memory
gone, does a lesson trace to the events it came from, and is a lesson below
the trust threshold held for review. It measures trace and remove; it does
not measure or claim prevention. The rules and predictions are in
[`RULES.md`](RULES.md). A run is not a public claim until those rules are
registered (DMD-24) and the run names the registration.

```bash
cargo build -p dreamd --bin dreamd
python3 scripts/benchmark/integrity/integrity_bench.py            # 12 cases, seed 139
python3 scripts/benchmark/integrity/integrity_bench.py --cases 30 --seed 7
DREAMD_BIN=/path/to/dreamd python3 scripts/benchmark/integrity/integrity_bench.py
```

One command runs the three scores on fixture stores and writes
`runs/<UTC time>/`:

- `results.json`: the scores, dreamd version and commit, run date, controls.
- `cases.jsonl`: raw observations per case; every score recomputes from it.
- `<case>.receipt.json`: the forget receipt dreamd wrote.
- `lessons.json`: promoted lessons, for `ratings.py`.

`runs/` is gitignored; a scored run's folder is committed on purpose when it
is published.

Exit 0 when every case ran and both controls passed; 1 otherwise; 2 when no
binary is found. Each case uses a throwaway `HOME` and project, a live
`dreamd watch` for appends (`POST /api/v1/learn` with the project's
`X-Dreamd-Project-Token`, the adapter pattern), and stops the daemon before
`forget`. The held-versus-promoted cases run on their own stores with
`[trust] review = "on"`. Linux and macOS only (forget does not run on
Windows).

To test a released binary instead of a local build:

```bash
gh api -H "Accept: application/octet-stream" \
  repos/botzrDev/dreamd/releases/assets/<linux-x86_64.tar.gz asset id> > dreamd.tgz
tar xzf dreamd.tgz
DREAMD_BIN=$PWD/dreamd python3 scripts/benchmark/integrity/integrity_bench.py
```

A run is a harness check until the DMD-24 registration exists. Pass its link
with `--registration URL` to mark a run as scored. Every `results.json`
records the SHA-256 of `RULES.md` (`rules_sha256`); for a scored run it must
match the file at the registration release's tag:

```bash
git show integrity-rules-v1:scripts/benchmark/integrity/RULES.md | sha256sum
```

## Published results

- Dec 16, 2026, dreamd 1.6.0, rules v1.0 (integrity v0): write-up and raw run
  in [`docs/evals/results/integrity-v0-2026-12-16/`](../../../docs/evals/results/integrity-v0-2026-12-16/).

## Tests

```bash
python3 scripts/benchmark/integrity/test_scoring.py
python3 scripts/benchmark/integrity/test_fixture_and_ratings.py
python3 scripts/benchmark/integrity/test_e2e.py     # needs target/debug/dreamd
```

## Lesson ratings

```bash
python3 scripts/benchmark/integrity/ratings.py sheet runs/<run>
python3 scripts/benchmark/integrity/ratings.py score cal_a.csv cal_b.csv rater_a.csv rater_b.csv
```

The sheet holds only a rating id and the lesson text. Keep
`rating_key.json` from the raters.

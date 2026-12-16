# WasTrue benchmark (ANTH-20 / ANTH-1)

Week-0 bake-off gate and scaffold for the neutral WasTrue benchmark.

```bash
# Reference/floor systems (self-proving oracle)
python3 scripts/benchmark/wastrue_bench.py --demo

# Replay determinism check
python3 scripts/benchmark/wastrue_bench.py --verify-determinism

# dreamd vs Mem0 vs Zep gate (requires MEM0_API_KEY, ZEP_API_KEY)
export MEM0_API_KEY=...
export ZEP_API_KEY=...
python3 scripts/benchmark/wastrue_bench.py --bakeoff
```

`dreamd` uses a throwaway `HOME` sandbox (see `scripts/alpha/alpha-suite.sh`). Build the binary first: `cargo build -p dreamd --bin dreamd`. The harness looks for it at `target/debug/dreamd`, so this must be a debug build.

`--demo` and `--verify-determinism` need no API keys. `--trials N` sets the trials per scenario. For `--bakeoff`, the keys can also come from a file of `export KEY=VAL` lines: pass `--env-file PATH`, or run `bash scripts/benchmark/run_bakeoff.sh [ENV_FILE]`, which sources the file (default `/tmp/anth20_bakeoff.env`) and then runs `--bakeoff`.

The bake-off design note is a private Linear document. It is not in this repository. The commands above are the runnable contract.

## Memory integrity benchmark

`scripts/benchmark/integrity/` measures trace and remove (DMD-139): removal completeness after `dreamd forget`, provenance correctness of lessons, and held versus promoted under the opt-in lesson review. One command, `python3 scripts/benchmark/integrity/integrity_bench.py`; rules and predictions in its [`RULES.md`](./integrity/RULES.md), usage in its [README](./integrity/README.md).

## Recall latency summary

`recall_summary.py` runs the Criterion recall bench (`cargo bench -p dreamd-core --bench recall`) and prints sample P50/P99 per corpus size; `--summarize DIR` reads existing samples without running cargo. Usage and method are in [`docs/benchmarks.md`](../../docs/benchmarks.md). Its unit tests are `python3 scripts/benchmark/test_recall_summary.py`.

## LongMemEval harness

`scripts/benchmark/longmemeval/` runs dreamd through LongMemEval's retrieval protocol next to the paper's `flat-bm25` row; see its [README](./longmemeval/README.md) and the notes in [`docs/evals/external-benchmarks.md`](../../docs/evals/external-benchmarks.md).

## Recall-quality gate

`python3 scripts/benchmark/recall_gate.py` runs three falsifiers against `target/debug/dreamd` (`DREAMD_BIN` overrides that path). Build the binary first: `cargo build -p dreamd --bin dreamd`.

Each row prints `pass` when the current ranker does not show that miss, and `fail` when it does. Exit 1 means at least one row failed. Exit 2 means the harness broke. The rows are a single bag query versus two anchors, a fat `skill_action` parent versus one specific child, and recall after `dream --no-llm` versus stuffing the log, including a lesson that is a copy of the representative event.

A run on 2026-11-05 printed `single_anchor=fail hub_drown=fail consolidation=pass`. BZR-1522 fixed the first row and BZR-1523 the second, so it now prints `single_anchor=pass hub_drown=pass consolidation=pass` and exits 0.

## Coding recall oracle

`python3 scripts/benchmark/coding_oracle.py --check` checks the frozen fixture and does not start a daemon. `python3 scripts/benchmark/coding_oracle.py` prints the live score. The published counts are in the repository [README](../../README.md) under Coding recall oracle.

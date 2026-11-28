# dreamd architecture

This document captures the load-bearing structural decisions for the running
codebase. Read it before touching the actor topology, the JSONL writer, or
the crate split.

## Contents

The spine, in reading order:

1. [Crate-split tripwires](#crate-split-tripwires) — the three-crate workspace
   and the exact conditions under which it splits.
2. [Actor model: `MemoryCoordinator` is the serialization point](#actor-model-memorycoordinator-is-the-serialization-point)
   — IPC topology and the single-writer durability path.
3. [Indexing and salience](#indexing-and-salience) — Tantivy schema, manifest
   versioning, query-time scoring.
4. [Dream cycle](#dream-cycle) — consolidation (deterministic, or opt-in
   LLM-composed with a deterministic fallback), decay, autobiography, and the
   two manual triggers.
5. [WAL / crash recovery](#wal--crash-recovery) — `dream_in_progress.wal`, and
   what "never mid-cycle" does and does not cover.
6. [API stability](#api-stability) — what the SPEC freezes and what it does not.
7. [Threat model](#threat-model) — the trust boundary, in one paragraph.

Supporting detail, after the spine:

8. [Writer-process lifecycle](#writer-process-lifecycle-weg-21--dr-118)
9. [API backpressure](#api-backpressure)
10. [Observability](#observability-weg-32--dr-004)
11. [Related docs](#related-docs)

## Crate-split tripwires

The workspace currently has three crates:

- `dreamd-protocol` — pure serde types (DR-102 / WEG-6).
- `dreamd-core` — the whole engine. Storage and paths: `layout`, `io`,
  `episodic`, `coordinator`, `registry`, `daemon_state`, `config`, `privacy`,
  `redaction`, `migrate`. Recall: `index`, `collector`, `salience`, `ingress`,
  `memory_store`. Dream cycle: `dream_cycle`, `consolidation`, `lessons`, `llm`,
  `decay`, `wal`, `autobiography`. Forget, branches, provenance: `forget`,
  `snapshot`, `memory_diff`, `bisect`, `provenance`. Transport: `server`
  (HTTP + daemon), `mcp`, `client` / `daemon_client`, `observability`.
  Not wired into recall or MCP: `vectors` (behind the non-default `vectors`
  feature).
- `dreamd` (the CLI crate, package name `dreamd`, dir `dreamd-cli`) — clap
  definitions in `cli.rs`, one module per subcommand under `commands/`.

Neither `dreamd-server` nor `dreamd-store` exists. Both names below are
extraction **triggers** — conditions to re-evaluate under — not workspace
members. Future splits will happen exactly when their tripwires fire, not
before:

- **`dreamd-server`** — WEG-21 landed (2026-05-14) without extracting a
  separate crate. Resolution: UDS binding, the HTTP surface, and the
  `MemoryCoordinator` supervisor all live in `dreamd-core` behind
  `pub mod server`. Module layout:
  - `crates/dreamd-core/src/server/uds.rs` — `bind_socket_raw` with orphan
    recovery and 0600 perms. `uds_server::bind_api_socket` wraps it for
    `dreamd watch`, which unlinks the socket on shutdown.
  - `crates/dreamd-core/src/server/http/` — the Axum router and handlers
    behind `/api/v1/*`. There is no separate server crate to point at; this
    directory is the whole HTTP surface.
  - `crates/dreamd-core/src/server/lifecycle.rs` — `Supervisor` owning the
    coordinator sender + handle.
  - `crates/dreamd-core/src/server/index_map.rs` — `IndexHandle` trait,
    `IndexError`, and `ProjectIndexMap<H>` (LRU cap 10, idle eviction 30 min;
    the policy itself lives in `project_resource_map.rs` and is shared with
    the daemon's per-project map of `project_runtime.rs` entries) with
    `TestIndexHandle`.
  - `crates/dreamd-core/src/server/tantivy_handle.rs` — the Tantivy-backed
    `TantivyIndexHandle` (`open` / `flush` / `shutdown` / `close`) and the
    open-time coverage pass. The indexer task is `server/indexer_actor.rs`; the
    watermark and `assess_index_freshness` are `server/index_freshness.rs`; the
    set difference between the log and the index (`cover`,
    `assess_index_coverage`) is `server/index_coverage.rs` (BZR-170 split;
    `tantivy_handle` re-exports the first two's public items).
  - `crates/dreamd-core/src/server/watch.rs` — `run_watch`: daemon boot,
    signal handling, and the bounded shutdown drain.

  **Re-evaluation triggers** (when, not if, to revisit the extraction):
    1. dreamd-core's compile time crosses an empirical threshold (rule of
       thumb: >2× the cold compile measured when the Tantivy dep landed).
    2. A second Rust binary consumer needs the server stack without
       pulling the index/dream/io modules along with it.

  Until one of those fires, the single-crate layout keeps the `cargo test
  -p dreamd-core` story simple and the supervisor adjacent to the
  coordinator it manages.

  Lints: every crate inherits the workspace `unsafe_code = "forbid"`
  (`[lints] workspace = true`), and no crate overrides it.

- **`dreamd-layout`** splits out when (and only when) a no-tokio consumer
  of layout appears. Today every layout caller already pulls in tokio
  indirectly via the coordinator; a split would create an empty re-export
  crate. The DR-002 plan anticipates a `dreamd-store` split too — the index
  and WAL code have landed inside `dreamd-core`, and no consumer has needed
  them without the rest of the crate, so that tripwire has not fired either.

Premature splits are reversible but costly: each split adds a `version =`
bump, a Cargo path entry, and a CI matrix dimension. The default answer to
"should this be a new crate?" is **no, until a tripwire fires.**

## Actor model: `MemoryCoordinator` is the serialization point

State management is an actor model. A single `MemoryCoordinator` tokio task
owns the mutable handle to `AGENT_LEARNINGS.jsonl`. API handlers, the
in-process MCP store, and the dream-cycle path send messages
(`AppendLearning`, `PrepareCycle`, `CommitCycle`, `Shutdown`) over a
`tokio::sync::mpsc` channel; only the coordinator writes. The one exception is
a CLI command run with no daemon (`dreamd dream`, `dreamd forget`,
`dreamd archive`, `dreamd memory checkout`): it rewrites the files in-process,
and `forget`, `archive`, and `checkout` refuse while a daemon is live.

The coordinator does **not** wrap its `File` in a `Mutex`. The `&mut self`
on `MemoryCoordinator::run` is the exclusivity guarantee — there is no other
handle to the file, so there is nothing to lock against. DR-103 specifies a
"`tokio::sync::Mutex<File>` owned by the coordinator" as a logical contract;
the implementation realises that contract by making the coordinator the sole
owner of an unwrapped `File`. The serialization is structural, not
lock-based.

Durability path for `AppendLearning` (`MemoryCoordinator::handle_append`, which
first checks the idempotency LRU and stamps the daemon-minted `id`,
`schema_version`, and `timestamp`, then calls `episodic::append`):

1. `serde_json::to_string(&learning)` — produce a single JSON line.
2. Ensure a trailing `\n`; reject a line over 4 KiB (`MAX_LEARNING_LINE_BYTES`).
3. `file.write_all(...)` — returns only once the complete prepared line has been
   written, or errors. It is not a single-syscall guarantee: `write_all` loops
   over the underlying `write` until the buffer is drained, so a line may reach
   the file through more than one write.
4. `file.sync_data()` — fdatasync to disk.
5. Await the hand-off of `IndexerMsg::Append` to the indexer task, then send
   `Ok(AppendOutcome)` over the oneshot.

The `POST /api/v1/learn` 201 response must not return until step 5 fires.
Concurrent third-party writers to the JSONL are explicitly out of scope
despite the looser language in PRD FR-1.2.

Single-writer serialization and fsync-before-ack are the two claims here that
draw the most scrutiny, so they should be checked against live evidence rather
than this summary of it:
[`../ARCHITECTURE.md` §1 "JSONL append durability"](../ARCHITECTURE.md#1-jsonl-append-durability)
for the decision and its constraints, [`../SPEC.md`](../SPEC.md) for the
on-disk contract those writes satisfy, and [`compared.md`](compared.md) for
how the guarantee lines up against Mem0 / Letta Code / MCP-ref / Cline Memory
Bank.

Blocking I/O note: the coordinator uses `std::fs::File`, so `write_all` and
`sync_data` block the tokio task. This is acceptable for v0.1 because the
actor already serializes mutations — there is no concurrency to preserve.
Do not introduce `tokio::fs` or `spawn_blocking` without benchmark evidence
and an ADR amendment; the cost of context switching per append likely
dominates the benefit at our target write rates.

The message enum `MemoryCoordinatorMsg` is `#[non_exhaustive]` so additions
stay non-breaking for downstream `match` consumers. Its variants today are
`AppendLearning`, `PrepareCycle`, `CommitCycle`, and `Shutdown`.

## Indexing and salience

Tantivy 0.27.0 backs episodic recall. The schema is defined in
`dreamd-core::index::build_schema()` — eleven fields: one TEXT field
(`content`), three FastFields for the salience inputs (`timestamp_sec`, `pain`,
`importance`), three more FastFields that are not read on the recall path
(`last_updated_sec`, and `recurrence` and `cited_event_count`, which are written
as 0), and four exact-match `STRING | STORED` fields (`layer`, `event_id`,
`skill_action`, `source_harness`). The fourth salience input, `recurrence`, comes
from a table built once per searcher from the `skill_action` terms
(`recurrence.rs`, `RecallReader`). One index holds two document layers: `episodic` events and
`semantic` lessons from `LESSONS.md` (AILAB-205, ids `lsn_<lesson id>`). The
semantic layer is still lexical BM25 × salience — not embeddings. Salience is
computed at query time by a custom collector (WEG-43) that reads the FastFields
and the recurrence table and combines BM25 × `exp(-age/14) × ...` — no indexed score, no nightly
re-rank (see `ARCHITECTURE.md` load-bearing decision #2).

The per-project index manifest at `<project>/.agent/.dreamd/index_manifest.json`
— the path is `AgentRoot::dreamd_dir()`, i.e. `.dreamd` under the project's
`.agent/` directory (`layout.rs`) — carries the schema version defined
by `dreamd-core::index::SCHEMA_VERSION`
(`index.rs` — `index/1.3` at time of writing, pinned by a guard test in the
same file). Read the constant, not this sentence: the value bumps
whenever the schema changes, and any copy of it in prose goes stale on the
next bump. `TantivyIndexHandle::open` writes the manifest on first index init
and checks it against the binary on every open. WEG-24-A binds:
never `rm` `.tantivy-writer.lock` / `.tantivy-meta.lock` — kernel handles
advisory flock.

On open, `<project>/.agent/.dreamd/index_manifest.json` is read
via `dreamd-core::index::check_manifest_version`. A missing manifest is
a pre-index state (`ManifestCheckOutcome::Absent`); the open writes one.

A manifest version **older** than the binary (`NeedsMigration`) does not wait
for a migration tool and does not merely warn — `TantivyIndexHandle::open`
**rebuilds the derived index in place** (`server/tantivy_handle.rs`).
It logs `"index schema outdated; rebuilding from JSONL"` and removes the index
directory, the manifest, and the progress watermark. The wiped index holds no
ids, so the coverage pass that every open runs (the set difference between the
log's ids and the indexed ones) re-indexes the whole log. The framing comment
above that match gives the reason in one line: **the index is a rebuildable
cache.**
No `dreamd migrate` step is involved in this path. The same wipe-and-rebuild
runs when Tantivy rejects the on-disk index with a schema error
(`IndexError::SchemaIncompatible`, the only variant that gates a wipe).

A manifest *newer* than the binary (`ManifestVersionError::TooNew`) makes
`open` return `IndexError::Other("index schema … is newer than binary …")`,
which `dreamd watch` surfaces as a startup failure — a hard error, not a
rebuild. The user must upgrade dreamd, or wipe the index directory to rebuild
under the older binary.

The scope of that self-heal is worth stating precisely, because the two halves
of schema versioning are governed by different rules.
[`../ARCHITECTURE.md` §4](../ARCHITECTURE.md#4-index-freshness-vs-jsonl-durability-v01-contract)
covers the **derived index cache**, which self-heals as described above.
[`../ARCHITECTURE.md` §7](../ARCHITECTURE.md#7-schema-versioning) covers the
**durable** store: every persisted episodic record carries
`schema_version: "1.0.0"` and daemon `state.json` carries
`schema_version: "1.0"`, on independent version streams, and a `dreamd migrate`
path must exist before either version changes. `dreamd migrate --from 1.0.0 --to 1.0.0`
is the shipped no-op stub (episodic `RECORD_SCHEMA_VERSION` only). It is the
durable store's problem, not the index's — do not cite it as a prerequisite for
an index schema bump.

### Query-time salience

Salience is **not stored** — it is recomputed per hit at query time
(`salience.rs` module doc), which is exactly what lets the index stay static and
removes any need for a nightly re-index pass. The formula
(`salience::salience`) is locked by `ARCHITECTURE.md`
[decision #2](../ARCHITECTURE.md#2-salience-is-query-time-not-indexed) and PRD
FR-4.2:

```rust
(-age_days / 14.0).exp() * (pain / 10.0) * (importance / 10.0) * (1.0 + (1.0 + dampen_recurrence(recurrence)).ln())
```

Read left to right: exponential recency decay (a 14-day e-folding constant —
see [Decay](#decay); **not** a half-life), times normalised pain, times
normalised importance, times a recurrence boost that saturates.

The ranking score is **BM25 × salience — a product, not a weighted sum**
(`collector.rs` module doc). `RecallResult` carries `bm25` (the raw,
pre-multiply score) and `salience` as separate fields, so `dreamd recall
--explain` can show both factors instead of one blended number.

**Property tests (WEG-47).** Monotonicity and finiteness invariants for the
formula above are enforced by a `proptest` suite in
`crates/dreamd-core/tests/salience_proptest.rs` (512 cases by default;
nightly CI sets `PROPTEST_CASES=1024`). Valid ranges: `age_days` ∈ \[0, 10000\],
`pain` / `importance` ∈ \[0, 10\], `recurrence` ∈ \[0, `u64::MAX`/2\]. Edge
cases: `pain=0` or `importance=0` → score 0; `recurrence=0` → ln factor 1.
The suite also checks that salience stays within its bound for every `f64`,
NaN and infinities included, that a future timestamp scores as written now,
that an out-of-range score counts as its bound (BZR-1237), and that `d` is
monotonic and at most 1.5 (BZR-1523).

Full derivation and lineage: [`salience.md`](salience.md).

### Read-after-write visibility (commit cadence and recall commit)

The indexer commits to Tantivy on a wall-clock cadence
(`DEFAULT_COMMIT_CADENCE`, default 5 seconds — `server/tantivy_handle.rs`), and
a recall (`search_nodes`, `GET /api/v1/recall`) with appends ahead of it asks
for a commit first (BZR-1437). The recall compares the coordinator's
`AppendMark::appended` with the index's `CommitMark::committed_appends`. Only
when appends are pending does it send `IndexerMsg::Flush`, which queues behind
those appends, and wait at most 1 s (`RECALL_FLUSH_TIMEOUT`). The persist step
reloads the recall reader right after each Tantivy commit, before it publishes
the commit mark. So a document appended at T+0 is found by any recall sent
after its append returned. If the indexer does not answer within the wait, the
recall searches the last commit, and the document is found after the next
cadence commit, worst case T+5s. The CLI readers open the index on disk and
see the last commit.

This is a *freshness* constraint, not a *latency* constraint. The
`<5ms P50 warm` recall latency applies to the query operation itself and
is unaffected by the commit cadence. The two must not be conflated in
public copy or benchmark commentary. To re-run the Criterion recall bench at
n=1k/10k/100k see [`benchmarks.md`](benchmarks.md); the last recorded values
are in [`../PERF.md`](../PERF.md).

A recall that follows an append pays for one commit; a burst of recalls after
one append commits once. A lower cadence (toward 1s) would make the CLI readers
fresher at the cost of higher I/O, but there is no user-facing cadence setting
(DR-307 / WEG-140, not shipped): the value is a constructor argument, and every
production caller passes `DEFAULT_COMMIT_CADENCE`.

For the forward-looking plan across a future Tantivy major bump — how each schema
field is consumed, the custom collector's Tantivy-internal assumptions, and what a
maintainer must re-verify before bumping — see
[`architecture/tantivy-migration.md`](architecture/tantivy-migration.md).

## Dream cycle

`dream_cycle::run_guarded_cycle` is the one sequencer (BZR-172); both triggers
are thin adapters over it. It runs the 409 in-progress guard, runs the
autobiography start check against `state.json`'s `autobiography_baseline`,
dispatches the filesystem phases (prepare, compose and
commit: `run_filesystem_phases` in-process, or `PrepareCycle` and `CommitCycle`
through the daemon's coordinator), records the new baseline, then runs the
index and autobiography phases (`run_post_phases`). `now_sec` is
caller-provided rather than read from the wall clock, so the deterministic path
is reproducible from its inputs.

Phase order is fixed (`dream_cycle.rs` module doc): **consolidation → decay →
index → autobiography.**

**The lesson body has two producers.** Cluster selection, the exemplar, the
pins, and the staged write are the same either way; only the prose, the
`citations` list, and the frontmatter `prompt_version` differ
(`consolidation::LessonBodySource`):

- **Deterministic** — the exemplar event's own `content`, with
  `prompt_version: "deterministic-only"` (`DETERMINISTIC_PROMPT_ID`). No network
  call. This is what `--no-llm` (or `x-dreamd-no-llm: 1`) forces, and what runs
  when no API key resolves.
- **LLM-composed** (since v0.1.1; taken only when an API key resolves) —
  `dream_cycle::compose_lesson_body` builds a prompt from the promoted cluster,
  prices it against `cost_cap_usd`
  ([`llm-cost-accuracy.md`](llm-cost-accuracy.md)), and awaits the model
  **before the stage opens**, outside the coordinator (`dream_cycle::compose`).
  The completion must end in a `citations:` trailer naming only events in the
  promoted cluster, and the commit re-checks that against its own selection
  (`dream_cycle::gate_at_commit`): records that landed during the model call
  can move the top cluster or its members, and then the body is the
  deterministic one. `prompt_version` is then
  `llm::VERSIONED_PROMPT_ID`. Composition is infallible by construction: a
  missing key, an over-cap estimate, an unpriced model, a transport failure,
  an empty answer, or an invalid citation trailer each fall back to the
  deterministic body. `.agent/personal/` reaches the prompt only with
  per-call consent (`--share-personal` / `x-dreamd-share-personal: 1`).

`consolidation::run_deterministic_dream_cycle` is the deterministic cycle
through the same plan (`plan::plan_cycle`), without the autosnap; it decays
too. The production path is `run_filesystem_phases`.

**Triggers: there are exactly two, and both are manual.** The CLI `dreamd
dream` (`Command::Dream` in `cli.rs`) and `POST /api/v1/dream`
(`server/http/router.rs`). **There is no scheduler** — nothing runs unless a
user or an agent asks for it, so do not read "nightly cycle" into any part of
this design. `--auto` is a hidden flag that exits 2. Auto mode is not
supported. `--dry` previews: it prints the `LESSONS.md` the cycle
would write and writes nothing, skipping the daemon proxy because a
`POST /api/v1/dream` is itself a write (AILAB-341). `--no-llm` is forwarded
through the proxy as a header. `--no-commit` skips the git step **and** the
daemon proxy: the cycle runs in this process and takes the project writer lock
first, so it refuses while `dreamd watch` or an in-process `dreamd mcp` holds
the project.

A real cycle also does two things that are not phases of their own:
`snapshot::stage_autosnap` saves a pre-mutation copy of the live files under
`.dreamd/branches/` and stages its `snap-*` ref, which lands with the cycle's
other outputs (see [`branching.md`](branching.md)), and the commit appends
the plan's `lesson_citation` / `recurrence` edges, carried by the redo WAL, to
`.dreamd/provenance/ledger.jsonl` after the renames (see
[`provenance.md`](provenance.md)).

### Clustering: a prefix tree over `skill_action`

`run_cluster_engine(agent_root, now_sec) -> Result<ClusterOutput, ConsolidationError>`
(`consolidation.rs`) builds a **prefix tree** over each event's
`skill_action`, split on `::`. Every event contributes a count to *every*
prefix of its own key: `split("::")`, then `parts[..len].join("::")` for `len`
in `1..=parts.len()` (`build_prefix_tree`). An event keyed
`a::b::c` therefore counts toward `a`, `a::b`, and `a::b::c`.

Assignment is **deepest-wins**: prefixes are visited longest-first, and a
prefix that promotes claims all its candidates (below), so each event is
claimed by the deepest promoted cluster that counts it
(`compute_promoted_clusters`, which `dreamd doctor --cluster-health` and
`dreamd dream --dry` share with the write path). Each event belongs to at most
**one** cluster. Membership lists fan out across the tree; claims do not.

The output is `ClusterOutput { promoted: Vec<PromotedCluster> }`, where
`PromotedCluster { cluster_key, events, salience_sum }`.

### Recurrence and promotion

A prefix promotes when at least `PROMOTION_THRESHOLD = 3` of its
**candidates** fall in the 30-day trailing window (`WINDOW_30_DAYS_SEC`, in
`compute_promoted_clusters`). The candidates of a prefix with two or more
segments are its events that no deeper promoted prefix has claimed, so a
parent never promotes on its children's events. The candidates of a
one-segment prefix are the events whose key is exactly that segment, so `rust`
does not collect unrelated `rust::*` one-offs. A prefix that promotes claims
every candidate, in the window or not. `WINDOW_7_DAYS_SEC` is deprecated and
read by nothing: every event inside it is also inside the 30-day window, so it
never changed a result. The counts are written to `semantic/recurrence_counts.json` as
`RecurrenceSidecar { schema_version: "1.0", clusters }` (`plan::plan_cycle`,
through `consolidation::sidecar_bytes`), and staged with the cycle's other
outputs. Recall does not read that file. Its `recurrence` is all-time and per
subtree: the number of alive episodic docs whose `skill_action` equals the
candidate's or extends it with `::` (`recurrence.rs`), where promotion counts a
prefix's unclaimed candidates in a window.

Of the promoted clusters, the **top `lesson_clusters`** are written to
`LESSONS.md`, one by default: ranked by `salience_sum` descending, then more
events, then the newest event, then `cluster_key` ascending
(`top_cluster_order`), skipping a cluster whose key is under or above one
already taken (`select_lessons`, DMD-145). Each contributes exactly **one**
`Lesson`, filed under its exemplar's id, in its own section of the file
(`LessonsDoc`). `pick_exemplar` ranks salience → pain → importance → lowest
`EventId`. With the LLM on, each lesson is one model call, and the cycle's
calls share one `cost_cap_usd`; a call that would pass what is left of it
writes that lesson's deterministic body. A cycle is still a narrow instrument:
at most `lesson_clusters` lessons per run, not a batch summarisation pass.
`dreamd forget` decides per section: a section whose lesson it removes leaves
the file, and the file is unlinked once no section is left.

A cycle that promotes **no** cluster plans the **unlink** of `semantic/LESSONS.md` if it is
present (`plan::plan_cycle`) rather than
writing an empty file — the never-dreamed state and the retired state are both
"the file is absent". Retirement is therefore structural, not scheduled: a
cluster that stops recurring simply fails the window test on the next cycle,
drops out of the file, and the post-cycle semantic pass turns that absence into
`delete_term(layer="semantic")` and a commit (`index_semantic_lessons`,
`server/indexer_actor.rs`), so recall stops serving the stale lesson without a
daemon restart. There is no expiry timer, no age filter, and no read-time
staleness check — one cycle run past the trailing window is the whole
mechanism. A malformed `LESSONS.md` is the deliberate exception: it leaves the
index untouched, because a corrupt file must never wipe the semantic layer. The
events the lesson cited **stay pinned** — retirement removes the derived document, not
the source events.

Every pass that resolves lessons records the ones it could **not** index — a
lesson whose exemplar is no longer in the episodic log is skipped rather than
indexed at score 0.0 — to `<project>/.agent/.dreamd/semantic_pass.json`
(`SemanticPassRecord`, `server/indexer_actor.rs`). `dreamd doctor` reads that
sidecar and names the skipped lessons, so a silently un-recallable lesson is
visible without the daemon running and without doctor re-parsing `LESSONS.md`
(AILAB-700). The malformed case writes nothing: the index was untouched, so the
previous record still describes it.

Pins are **unioned, never unset**. `cited_pins` maps every unpinned cited
record to `pinned = true` and never to `false`, so a cycle
can pin an event it cites but can never clear a pin it did not set
(`consolidation.rs` module doc; SPEC §67 / WEG-426). "Cited" is every
`Lesson.id` plus every id in the file-level `citations` frontmatter
(AILAB-200). `dreamd archive --force-unpin` is the operator's way to clear a
pin.

### Decay

Two distinct mechanisms share the word "decay". Keep them apart in prose and in
your head:

- The **recency term inside the salience formula**, `(-age_days / 14.0).exp()`
  (`salience::salience`), is a 14-day **e-folding time constant**: salience falls
  to `1/e` of its starting value after 14 days. It is **not** a half-life —
  the half-life of that curve is ~9.7 days, and calling it one is a factual
  error. It is evaluated at query time and never moves a record on disk.
- The **decay pruner** (`decay.rs`) is what actually archives records off the
  hot path. Its effective gate is **`!pinned && age > 90d`**
  (`DECAY_AGE_THRESHOLD_SEC`, `decay.rs`) — age alone, not age plus
  interest. Pinned records are **never** archived (the first check in
  `should_decay`), and neither are records the same cycle's plan pins
  (`decay::plan_decay` skips them). Archived records are appended to
  `.agent/.dreamd/snapshots/<YYYY-MM-DD>.jsonl`, never deleted. The day's file
  is staged as a full copy beside the pruned log (`decay::merge_archive`), so
  the two land together.
  Each archived line is the log's line, byte for byte. A line whose id is
  already in that day's file is not appended again.
- `DECAY_SALIENCE_THRESHOLD = 2.0` is evaluated in `should_decay`
  but **cannot currently discriminate**. The pruner scores
  through `RecurrenceContext::decay()`, hardcoded to recurrence `0`
  (`salience.rs`), so past 90 days the recency term alone caps
  salience at `exp(-90/14) ≈ 0.0016` — below `2.0` even at maximum pain and
  importance. Read the constant as a **defensive floor**, not a live filter:
  it is retained so a future change to decay-phase recurrence cannot silently
  start archiving high-salience records.

### Autobiography

The final phase git-commits through `git2` into the user's **outer project
repo**. It commits exactly
`TRACKED_PATHS = [".agent/semantic/LESSONS.md", ".agent/episodic/AGENT_LEARNINGS.jsonl"]`
(`autobiography.rs`) under the fixed identity
`dreamd <noreply@dreamd.dev>` with the message shape
`dreamd: cycle YYYY-MM-DD`, and reports
`Committed(Oid)` / `Unchanged` / `NoRepo` / `Skipped(SkipReason)` (`AutobiographyOutcome`).

The phase is **best-effort**: a failure logs at ERROR and the cycle still
succeeds (`dream_cycle::run_post_phases`). The memory is the JSONL and `LESSONS.md`;
the commit is a convenience layered on top of them.

**The start check (BZR-1467).** Whether to commit is decided at **cycle start,
not commit time**, by comparing bytes, not by asking git for status
(`autobiography::check_dirty_at_cycle_start`). A tracked file counts as
dreamd's when the bytes on disk are bytes a dream cycle wrote:

- `LESSONS.md`: absent, equal to HEAD's blob, or equal (by SHA-256) to the
  baseline's `lessons_sha256`;
- the episodic log: absent, HEAD's blob a byte prefix of it, or its first
  `log_len` bytes hashing to the baseline's `log_sha256`. Bytes after either
  prefix are appends, and appends come through the coordinator;
- with no baseline, a file HEAD does not track.

The baseline is `state.json`'s `autobiography_baseline`. After every
successful dispatch, `--no-commit` included, the sequencer records what the
cycle left (`autobiography::record_baseline`). A file that was clean at cycle
start advances; a file that was not keeps its old entry. So a hand edit, or a
`dreamd forget`, `archive --force-unpin` or `memory checkout` that leaves
bytes neither HEAD nor the baseline explains (they rewrite the store outside a
cycle), holds the commit on every later cycle until the user commits that
file, and only that file is named. A `memory checkout` that restores an older
`LESSONS.md` is held the same way until it is committed. A store with no baseline
yet whose files differ from HEAD skips once with reason `no_baseline`, and the
next cycle compares against the baseline that cycle recorded. A fresh store's
untracked files are dreamd's, so its first cycle commits. A failed check
records no baseline, and the commit runs as if the start were clean.

The cycle **still runs** when the commit is held, with a WARN naming the
files, and the skip is recorded in `state.json` (`last_autobiography_skip`).
The check also guards `LESSONS.md` (DRM-115). When it finds that the file
holds bytes no cycle wrote, on the `user_dirty_tree` and the `no_baseline`
route alike, the cycle keeps the file: it makes no model call, and the plan
neither writes nor unlinks `LESSONS.md`. It still pins, and lists ledger edges
for, what the held file cites, if it parses, and the log's pins and decay run
as usual. A held file never becomes the baseline: with no previous baseline,
`lessons_sha256` is recorded as `None`, which matches no file. So the hold
lasts until the user commits the file or deletes it. The log has no such
hold; its rewrites keep the user's lines through `patch_lines`.

**Where the commit may go (DRM-116).** The commit is made only when git's
state is clean (`Repository::state`) and HEAD names a branch. A merge,
rebase, `git am`, cherry-pick, revert or bisect in progress skips it first,
each with its own reason (`merge_in_progress` …, so a bisect says bisect),
then a detached HEAD (`detached_head`), and both are checked before the
dirty-start hold. The cycle still runs and the baseline is still recorded, so
after a cycle on a detached tag and a `git checkout` back to the branch, git
carries the modified files over and the next cycle commits them there.
Before 1.4.0 that commit landed on the detached HEAD, and the checkout dropped
the cycle's learnings from the live store.

**What the commit holds.** The tree is HEAD's tree plus the two tracked
paths, built in an in-memory `git2::Index`: a present file is staged and
copied in, an absent one (a store that never promoted, or a retired
`LESSONS.md`) is removed. The user's other staged files stay staged and stay
out of the commit, and the repo index afterwards records the two paths as
committed. A file HEAD does not track and `.gitignore` ignores is neither
checked nor committed; one HEAD already tracks is committed even if ignored,
as git does. When the new tree equals HEAD's, the outcome is `Unchanged` and
no empty commit is made. Paths resolve through the project root: the
canonical project root minus the canonical repo workdir, joined with each
tracked path, so a project nested inside a larger repo checks and commits its
own `.agent/` files.

**Where a skip shows.** `dreamd dream` prints
`autobiography::skip_message` on its own line after `dream cycle complete …`,
in-process and through the daemon proxy. `POST /api/v1/dream`'s 200 body has
an `autobiography` object (`outcome`: `committed`, `unchanged`, `no_repo` or
`skipped`, with `reason` and `files`). `dreamd doctor` prints the last skip's
reason and files.

## WAL / crash recovery

The dream cycle's filesystem phases plan their outputs, stage them, then commit them with
one redo log at `.agent/.dreamd/dream_in_progress.wal`, resolved through
`agent_root.wal_path()` (`wal.rs`, `stage.rs`, `layout.rs`).

The file holds `RedoWal { schema_version, format: "redo/1", renames, unlinks,
edges }` as pretty JSON. Each rename is `{ from, to }`: `from` is a staged file under
`.dreamd/stage/<cycle>/`, `to` a live path; each unlink is a live path. Every
path is relative to `.agent/`. Each edge is `{ kind, from, to }`, a ledger edge
of the cycle's plan, in order; `edges` is required. It has no `intents` key, so a pre-1.1.0 binary
fails closed on it. Its `STATE_SCHEMA_VERSION = "1.0"` (defined in
`daemon_state.rs`, re-exported from `wal.rs`) is versioned **independently** of
the episodic record schema — see
[`../ARCHITECTURE.md` §7](../ARCHITECTURE.md#7-schema-versioning).

Lifecycle:

- `begin_cycle(agent_root, kind, now_sec)` moves `state.json` to `in_progress`
  and opens an empty `Stage` at `.dreamd/stage/<kind>-<now_sec>/`. It writes no
  WAL. It refuses when `.agent/` does not exist rather than create a store, and
  refuses while a WAL is pending.
- The cycle reads the log and `LESSONS.md` once, `plan::plan_cycle` computes
  every output (a pure function: no file, no clock), and `Stage::apply_plan`
  stages it. `Stage::put` writes each output into the stage dir under a fresh
  name and fsyncs it; `Stage::unlink` records a removal; `Stage::record_edges`
  keeps the plan's ledger edges for the WAL. Nothing live changes while the
  cycle stages.
- `commit_cycle` fsyncs the stage dir, writes the redo WAL with `write_atomic`
  — the commit point — and applies it with `roll_forward`: the renames, then
  the unlinks, an fsync of each target directory, the append of the WAL's
  edges, `state.json` to `complete`, and the WAL's deletion. It then removes the stage
  dir.

`state.json` is read and patched through the typed
`daemon_state::{read_daemon_state, update_daemon_state}` pair (AILAB-167), so a
status change does not wipe `last_dream_cycle_at` or the autobiography skip
marker.

**One stage spans both filesystem phases (ARCH-2).** The filesystem phases are
`dream_cycle::prepare` (the one read of the log, and the selection), then
`dream_cycle::compose` (the model, awaited before the stage opens), then
`dream_cycle::commit`: `begin_cycle → autosnap ref → read of LESSONS.md → plan
(consolidation + decay, the citation gate re-run) → apply_plan → commit_cycle`
— one plan, one stage and one commit, not one per phase. `wal::stage_and_commit`
runs the steps between `begin_cycle` and `commit_cycle` as one closure. An error
in it, or in `commit_cycle` before the WAL is at its path, removes the stage and
the WAL temp and sets `state.json` to `failed` in the same process (BZR-1532), so
the next cycle runs without a restart. An error after the WAL is at its path is
retried once with `roll_forward`; a second failure leaves the WAL for the next
writer.

**Recovery.** `wal::recover_if_needed(agent_root, ledger)` returns
`RecoveryOutcome::{Clean, RolledForward { renamed, unlinked }, Recovered {
cleaned_files }, CommittedButUnclean}`. It has three arms, and every one ends
by wiping `.dreamd/stage/`:

- **No WAL.** A WAL temp left by a crash inside the WAL's own write is
  removed, any stage dir is wiped, and the outcome is `Clean`.
- **A `redo/1` WAL.** The cycle reached its commit point, so `roll_forward`
  finishes it — the same code `commit_cycle` runs. A rename whose `from` is
  gone already happened and is skipped; an unlink of an absent file is done.
  State goes to `complete`; the outcome is `RolledForward`.
- **A legacy WAL** (`intents`, no `format`, written before 1.1.0) keeps its old
  meaning: with `Commit`, state goes to `complete` and the outcome is
  `CommittedButUnclean`; without it, each intent's temp file and its `.tmp`
  neighbour are deleted, state is set to **`failed`**, and the outcome is
  `Recovered`.

Any other `format`, and any redo path that is absolute, contains `..`, or
points at the wrong side of `.dreamd/stage/`, fails closed
(`WalError::UnknownFormat`, `WalError::BadRedoPath`) and touches nothing.

`recover_on_startup` has one caller, `WriterLock::acquire`. It therefore runs
in every process that takes the project writer lock (`run_watch`, the daemon's
lazy per-project open, in-process `dreamd mcp`, and the CLI writers), before
any store access, with the lock's provenance ledger already open. Just before
it, `acquire` resets a `state.json` left at `in_progress` with no WAL to
`failed`: the lock was free, so no cycle can be running. A `state.json` that
does not parse refuses the lock with `WalError::State`, which names the file,
not the WAL; a `Repair` acquire first moves it to `state.json.corrupt-<date>`
and writes a fresh one (DMD-88). Inside the lock
holder, a concurrent trigger is refused rather than queued. The daemon's guard
is the coordinator's open cycle plus `state.json`, both checked inside
`PrepareCycle`, so two triggers cannot both pass: the second gets
`CoordinatorError::CycleInProgress` while the first one's ticket is alive or
`state.json` says `in_progress`, and the HTTP layer maps that to 409. A cycle that
fails before its commit point has already set `failed`, so it does not hold the
guard (BZR-1532).
`dream_cycle::ensure_not_in_progress` (the `state.json` half) also runs first in
`run_guarded_cycle`, as an early check. The lock refuses a second process
before it gets that far.

The crash sweep (`crash_sweep.rs`) pins all of this. It crashes a promoting
cycle, a retiring cycle, and two forgets at every crash point in turn,
recovers, and asserts the store is byte-for-byte pre-cycle (and `failed`) or
post-cycle (and `complete`), never a mix. A crash that left the WAL must end
post-cycle, and so must a crash inside each recovery's own roll-forward. Its
error sweep injects one I/O error at each point instead, and checks the store in
the same process, with no recovery: pre-cycle and `failed` before the commit
point, post-cycle and `complete` after it (BZR-1532).

**Two carve-outs that must not be overstated:**

1. Recovery **rolls forward** a committed cycle (the WAL exists) to
   `complete`. A crash before the commit point leaves a stage directory, which
   the next writer's recovery removes, and an error there is cleaned up by the
   failing process itself (BZR-1532). Either way that cycle lands in `failed`
   and the next cycle starts from the untouched store.
2. **Tantivy index mutations are not WAL-protected** (`wal.rs` module doc;
   `ARCHITECTURE.md` §3). The "a reader never sees a mid-cycle store"
   invariant holds for the **durable** store — the JSONL, `LESSONS.md`, the
   recurrence sidecar, the decay archive and the autosnap ref — **not** for the
   derived index. The index is a rebuildable cache (see
   [Indexing and salience](#indexing-and-salience)) and is allowed to lag or be
   rebuilt outright.

Deep dives: [`architecture/durability.md`](architecture/durability.md) for the
full durability argument, and
[`../ARCHITECTURE.md` §3 "Dream cycle WAL"](../ARCHITECTURE.md#3-dream-cycle-wal)
for the mermaid sequence diagram and the scope line. This section
summarises both rather than restating them.

## API stability

**`/api/v1` is the HTTP surface that shipped in 1.0.0.** That release did not
publish a separate stability guarantee for it. Request shapes, response shapes,
and status codes can still change; each breaking change is called out in
[`CHANGELOG.md`](../CHANGELOG.md). Pin an exact version and read the changelog
before upgrading. The endpoint list — `learn`, `recall`, `preferences`,
`health`, `dream`, `observability/salience`, and the `migrate` 501 stub — lives
in [`http-api.md`](http-api.md) and is not duplicated here.

**The on-disk contract is the other promise.**
[`../SPEC.md`](../SPEC.md) v0.2 freezes folder layout, the episodic node schema
(`schema_version` `"1.0.0"`), the salience formula, and the dream-cycle output
shape. Breaking any of those requires SPEC v0.3+ and a documented migration
path (`SPEC.md` §Versioning). That freeze says nothing about the HTTP API; SPEC
places transport (stdio, HTTP, Unix socket, MCP) out of scope. The durable
artifact is the contract; the socket is an implementation detail of one reader
of it.

The practical consequence: a consumer that reads `.agent/` off disk is
insulated from everything this section permits. A consumer that speaks HTTP is
not.

## Threat model

The trust boundary is the local machine and the invoking uid. On Unix the API
is served over a Unix domain socket created with `0600` permissions
(`chmod_0600` in `server/uds.rs`), and `peer_uid_middleware` — the outermost
router layer (`build_router` in `server/http/router.rs`, WEG-72 / DR-407) —
rejects with 403 any peer whose uid does not match the daemon owner's,
including a peer whose uid cannot be determined at all. The uid is read via
`SO_PEERCRED` on Linux and `getpeereid` on macOS. The socket is one per user,
at `~/.agent/dreamd.sock` unless `DREAMD_SOCK` is set. **Unix `dreamd watch` has no
TCP listener** (`--bind` / `--insecure` exit 2 there). Two listeners are TCP,
and both default to loopback and refuse a non-loopback address without
`--insecure`: Windows `dreamd watch` (`127.0.0.1` on an ephemeral port, with a
bearer token from `~/.agent/auth.json` in the slot peer-UID holds on Unix), and
the opt-in `dreamd mcp --bind` Streamable HTTP server (non-default `mcp-http`
feature, unauthenticated). See `ARCHITECTURE.md` §5. That is the whole posture
at this altitude. The canonical
threat model, the socket-auth middleware detail, and the disclosure policy live
in [`../SECURITY.md`](../SECURITY.md). Do not re-derive the threat model here;
link it.

## Writer-process lifecycle (WEG-21 / DR-118)

`server::Supervisor` owns the `MemoryCoordinator` task and the canonical
`mpsc::Sender` into it. Per the 2026-05-14 PM+architect decision (option a),
`MemoryCoordinator::run()` is NOT modified — the shutdown-drain invariant
lives entirely in the lifecycle layer:

1. Drop every issued sender clone (per-connection client tasks finish first).
2. Send `Shutdown { response_tx }` over the supervisor's retained `tx`.
3. The coordinator handles every message queued **ahead of** `Shutdown`
   because the actor loop reads in FIFO order from a bounded channel.
4. `Shutdown` is terminal: the arm closes the receiver and discards anything
   queued **behind** it, so a late sender gets a dropped response channel or a
   typed `mpsc::error::SendError` (wrapped here as `SupervisorSendError`) —
   never a false success. The supervisor unit tests assert both halves of
   this contract.

That is `Supervisor::shutdown(self)`, which tests use. The daemon cannot take
that path — `run_watch` only holds an `Arc<Supervisor>` that live connection
tasks may still share — so production shutdown (SIGINT / SIGTERM) is
`drain_daemon` in `server/watch.rs` (AILAB-162): unlink the socket first, then
`Supervisor::drain(&self)` (the same `Shutdown` message, without step 1 and
without joining the task), then shut down or flush the primary index so the
last uncommitted batch lands. The whole drain is bounded by `DRAIN_TIMEOUT`
(30 s, AILAB-748). A drain that times out can skip the final index commit,
which the next open's coverage pass heals; it does not undo a JSONL line that
was already acknowledged.

There is no daemonize path. `dreamd watch` runs in the foreground, and
`dreamd service install` (systemd `--user` unit, AILAB-190; macOS LaunchAgent,
AILAB-169; Windows logon scheduled task, AILAB-203) supervises that process
(ARCHITECTURE.md §8).

## API backpressure

The coordinator channel is bounded at `COORDINATOR_CHANNEL_CAPACITY = 256` (constant in
`dreamd-core::server::lifecycle`). This is a round number chosen before load testing
and not re-tuned since.

All API handlers must call `Supervisor::try_send` rather than cloning the raw `tx` via
`sender()`. `try_send` applies a 100ms `COORDINATOR_SEND_TIMEOUT`; on expiry it returns
`CoordinatorSendError::Full`, which the handlers map to HTTP 503 +
`Retry-After: 1` with the body `{"error":"coordinator busy, retry"}`. On
`CoordinatorSendError::Closed` the daemon is shutting down; the response is 500
`"coordinator unavailable"` with no retry header. The timeout covers only the
enqueue: once a message is in the inbox, the handler waits for the reply with no
deadline.

**Why a method, not `sender()`:** HTTP handlers reach the supervisor through
`AppState`; routing them through `try_send` prevents bypassing the timeout contract
and keeps the shed-load enforcement point singular. `sender()` hands out a raw
clone for callers that own their lifetime — the in-process MCP store
(`memory_store::InProcessStore`) sends on one with a plain awaited `send` and no
timeout, so in-process appends wait rather than shed.

**Dream cycle routing:** the cycle's reads and writes of the log run **through** the
coordinator, not beside it; its model call does not. `POST /api/v1/dream` sends
`MemoryCoordinatorMsg::PrepareCycle` over the same mpsc channel as appends. The actor
reads the log once, selects the lesson, keeps both as its open cycle, and returns the
selection with a `CycleTicket`. The handler's task then composes the lesson body
(`dream_cycle::compose`, including any LLM call) with no actor involved, and sends
`MemoryCoordinatorMsg::CommitCycle` with the ticket and the body. The actor plans over
the lines Prepare read plus every line appended since, then stages and commits
(`dream_cycle::commit`: consolidation and decay as one plan, staged and committed by one
redo WAL). If the log changed outside dreamd during the model call, the commit reads the
whole log again and writes the deterministic body. The handler runs this sequence on a
spawned task, so a client that disconnects does not cancel a cycle the daemon accepted.
`dreamd forget` does not go through the coordinator: it runs `forget::cascade`
in-process and refuses while a daemon is live.

The reason is fd ownership (WEG-271). The cycle's commit can replace
`AGENT_LEARNINGS.jsonl` by rename (a planned pin or prune), which orphans the coordinator's long-lived
`File` — subsequent appends would land on an unlinked inode and be silently lost. Committing
in the actor lets it reopen `self.file` (with `O_APPEND`) as part of the same
message, on every exit path, error included, so there is no window in which the
coordinator holds a stale fd. `now_sec` / `cycle_date` are supplied by the caller so the
cycle stays wall-clock-free and deterministic in tests; Prepare fixes `now_sec`, and the
commit plans with the same value (see the `PrepareCycle` variant doc).

Three consequences follow, and all are load-bearing:

- Appends **interleave with the compose**. Only `PrepareCycle` and `CommitCycle` occupy
  the actor, and both are file I/O with no model call, so a slow or retried model call
  never holds the inbox. The in-progress guard lives in the actor: its open cycle, which
  a dropped ticket releases, plus `state.json`, both checked inside `PrepareCycle`.
- Backpressure applies to `dream` the way it does to `learn` at the start of a cycle:
  `PrepareCycle` goes through `try_send`, and a full channel returns 503 +
  `Retry-After: 1` (`handlers/dream.rs`). `CommitCycle` waits for inbox space instead,
  because by then the model call is spent and the commit is a bounded file operation.
- The cycle must be routed to the coordinator that **owns** the target project root, not
  the boot coordinator, or project B's cycle would prune project A's JSONL
  (`state.resolve_supervisor` in `handlers/dream.rs`; WEG-272).

The compose and the post-filesystem phases run outside the coordinator. Index work is handed to the
indexer task over its own bounded channel (`DEFAULT_INDEXER_CHANNEL_CAPACITY = 1024`,
`server/indexer_actor.rs`), and the autobiography commit runs after it in `run_post_phases`
(`dream_cycle.rs`) — outside the coordinator and best-effort. It is not, however,
insulated from appends: the indexer is a single task, so a `Resync`,
`IndexSemanticLessons`, or `PruneDecayedEvents` pass occupies it while appends queue, and
an append that finds the 1024-slot channel full now parks the coordinator on its awaited
`send` until the indexer takes the message (`coordinator.rs::route_to_indexer`).

## Observability (WEG-32 / DR-004)

`dreamd_core::observability::init_tracing` installs the process-wide `tracing`
subscriber exactly once, at the top of `cli::run()` before subcommand dispatch.
The `tracing` facade and its macro callsites already exist throughout the crate;
this baseline is what makes them emit. No per-subcommand init. Per-request
enrichment is the HTTP layer's job: `build_router` opens one INFO `http` span
per request and emits one `http request` event into it, with a generated
`x-request-id` (AILAB-189; see [`observability.md`](observability.md)).

Two layers:

- **Console → stderr, always.** stdout is reserved for the MCP JSON-RPC channel
  (`rmcp::transport::stdio`), so logs must never write to it. The format is
  human-readable text whether or not stderr is a terminal, with ANSI colour
  only on a terminal (detected with `std::io::IsTerminal` — no `atty` crate).
  `DREAMD_LOG_FORMAT=json` prints one JSON object per line instead
  (BZR-1470).
- **File → `~/.agent/dreamd.log`, JSON always — daemon only.** Only `dreamd
  watch`, the long-running daemon, installs this layer; every other invocation
  (`init`, `status`, `doctor`, `dream`, `reset`, `mcp`, bare `--version`, …)
  calls `init_tracing(None)` and is console-only on stderr. The gate is
  `cli::wants_daemon_log` (AILAB-184). `watch` opens the file only after it
  has bound its socket (DRM-119), so a `watch` that stops at the lock, the
  config or the bind writes nothing there, and a running daemon's log is left
  as it was. The lines `watch` logs before the bind are held in memory, up to
  1 MiB, and written first when the file opens. The file is **appended to**,
  never truncated. At a start, a file of 8 MiB or more is renamed to
  `dreamd.log.1`, replacing an older `.1`; there is no rotation during a run.
  It is mode `0600`, whether new or existing, like the socket. A daemon on a
  `DREAMD_SOCK` other than the default logs to `<socket>.log`, so two daemons
  never share one file. `mcp` is long-running but excluded too: IDEs spawn
  several concurrently, and their lines would interleave in one file. Written
  through a non-blocking appender (`tracing-appender`); the returned
  `WorkerGuard` is bound as `_log_guard` in `run()` and held until the process
  exits, since dropping it early discards buffered file logs. The path is
  resolved via `DaemonHome::log_file_for(socket)`, never hardcoded.

Each layer has its own filter, from the `DREAMD_LOG` env var
(`error|warn|info|debug|trace`, standard `EnvFilter` syntax). When it is unset,
empty or invalid, dreamd's own targets log at `info`, every other target
(tantivy, rmcp, hyper, tower-http, …) at `warn`, and the per-request `http`
span and `http request` event reach `dreamd.log` only, so `dreamd watch`'s
console shows its start and stop lines and warnings, not every request. A set
`DREAMD_LOG` replaces both defaults and applies to both layers:
`DREAMD_LOG=info` brings library INFO and the request lines back to the
console, and `DREAMD_LOG=off` silences both. `DREAMD_LOG` is owned here
(DR-004 / WEG-32), not by the config loader.

If the log directory is not writable, `init_tracing` degrades to console-only
and returns `None` rather than failing. `try_init` makes the call idempotent.

## Related docs

- [`../ARCHITECTURE.md`](../ARCHITECTURE.md) — load-bearing engineering
  decisions and crate boundaries. §2 salience, §3 the WAL sequence diagram, §4
  the index-cache contract, §7 the durable schema-version streams.
- [`../SPEC.md`](../SPEC.md) — the on-disk `.agent/` contract: folder layout,
  episodic node schema, salience formula, dream-cycle output shape.
- [`spec/README.md`](spec/README.md) — two-page digest of that contract for
  adapter authors (layout; record and `LESSONS.md` schemas).
- [`../SECURITY.md`](../SECURITY.md) — canonical threat model, socket auth,
  disclosure policy.
- [`architecture/durability.md`](architecture/durability.md) — WAL + JSONL
  durability deep-dive.
- [`architecture/tantivy-migration.md`](architecture/tantivy-migration.md) —
  what a maintainer must re-verify before a Tantivy major bump.
- [`salience.md`](salience.md) — the salience ranking formula, factor by factor.
- [`http-api.md`](http-api.md) — `/api/v1/*` endpoints, headers, status codes.
- [`llm-cost-accuracy.md`](llm-cost-accuracy.md) — the dream cycle's LLM cost cap.
- [`branching.md`](branching.md) / [`provenance.md`](provenance.md) — the
  `.dreamd/branches/` and `.dreamd/provenance/` formats.
- [`observability.md`](observability.md) — request tracing, recall citations,
  the salience report.
- [`compared.md`](compared.md) — comparison vs Mem0 / Letta Code /
  MCP-ref / Cline Memory Bank.

`PRD`, `DR-`, `WEG-`, `AILAB-`, and `BZR-` identifiers in this document refer
to planning notes and tickets that are not part of the public repository.

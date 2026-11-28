# `.agent/` — Portable Memory for AI Coding Agents

**Status:** v0.2 · 2026-11-06

Conformance keywords (MUST, SHOULD, MAY, MUST NOT) are used per [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

## Thesis

`.agent/` is a directory convention any AI coding agent or harness can read from and write to in order to share runtime memory across tools. It sits beside [`AGENTS.md`](https://agents.md) and [`SKILL.md`](https://www.anthropic.com/news/skills) in a project root. This spec defines the folder layout, the JSON record schema, a salience formula for ranking recall, and a consolidation contract called the *dream cycle*. It does not mandate a storage engine, an LLM, a transport, or a daemon — those are implementation choices. **AGENTS.md is what you wrote down. `.agent/` is what your agent learned.**

**Design principle (informative).** The portable record is natural-language `content`. Text is the one representation every model and harness can consume without translation, which is what makes `.agent/` portable across tools by construction — a model-specific representation (an embedding from one encoder) is not portable to a different model. Implementations MAY build any index they like over `content` (lexical, vector, or hybrid) as private derived state, but the canonical, shared, cross-harness record remains the natural-language node, never a model-specific representation.

## Relationship to `AGENTS.md` and `SKILL.md`

| File | Author | Role |
|---|---|---|
| [`AGENTS.md`](https://agents.md) | Human | Project rules, conventions, build/test commands. |
| [`SKILL.md`](https://www.anthropic.com/news/skills) | Human | Capability bundles invoked on demand. |
| `.agent/` | Machine | Evolving runtime memory: episodes, lessons, preferences. |

`.agent/` does not replace either. A project may use any combination of the three.

## Folder layout

A compliant `init` scaffolds:

```
.agent/
  working/      # Short-lived scratchpad for the active session. Format and lifecycle are implementation-defined. Implementations MAY omit `working/`.
  episodic/     # Append-only JSONL log of timestamped events. Canonical file: AGENT_LEARNINGS.jsonl.
  semantic/     # Lessons distilled from episodic by the dream cycle. Canonical file: LESSONS.md.
  personal/     # User preferences scoped to the human, not the project. Markdown. Implementations MUST NOT include `personal/` contents in any LLM invocation (local or remote) without explicit per-call user consent. In the reference implementation that consent is `dreamd dream --share-personal`, or the `x-dreamd-share-personal: 1` header on `POST /api/v1/dream`; it authorizes exactly the one cycle it is passed to and is never persisted. The dream cycle MUST NOT distill `personal/` into `semantic/`.
```

All text files MUST be UTF-8. `.agent/` is checked into the project's repo. Implementations MAY keep derived state (indexes, snapshots, write-ahead logs) under a hidden subfolder such as `.<impl>/`; such state MUST be `.gitignore`d.

## Node schema (episodic)

Each line in `episodic/AGENT_LEARNINGS.jsonl` MUST deserialize into the following JSON shape:

```json
{
  "schema_version": "1.0.0",
  "id": "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV",
  "timestamp": "2026-05-08T10:55:00Z",
  "source_harness": "claude-code",
  "skill_action": "rust::error_handling::axum_rejection",
  "content": "Axum requires custom Error types to implement IntoResponse. Do not use `unwrap()` in route handlers.",
  "pain": 7.5,
  "importance": 8.0,
  "pinned": false
}
```

**Required fields**

| Field | Type | Notes |
|---|---|---|
| `schema_version` | string | Exactly `"1.0.0"` for this revision of the schema. The SPEC version and `schema_version` evolve independently; the SPEC is currently v0.2. |
| `id` | string | MUST be lexically sortable by creation time. The reference reader stores `evt_` plus 26 Crockford base32 characters (a ULID) and skips any other spelling, including UUIDv7. Assigned by the writer. |
| `timestamp` | string | ISO 8601 with explicit UTC offset (e.g., `2026-05-08T10:55:00Z`). |
| `source_harness` | string | Writers SHOULD send a lowercase ASCII identifier matching `[a-z0-9_-]+`. These names are reserved for their owners by convention: `claude-code`, `cursor`, `cline`, `opencode`, `aider`, `continue`. The reference implementation stores the string it is given. It does not check the pattern and it does not map a name to an owner. |
| `skill_action` | string | Hierarchical clustering key. Segments match `[a-z0-9_]+`, separated by `::`. Total length ≤ 256 bytes. Implementations SHOULD lowercase. The reference implementation visits every `::` prefix deepest first. A prefix promotes when at least the threshold of its events that no deeper promoted prefix has claimed fall in the window. A one-segment prefix counts only events whose key is exactly that segment. So `rust::errors::a` and `rust::errors::b` can promote together as `rust::errors`, but `rust` does not collect unrelated `rust::*` one-offs. Each event is claimed by one promoted cluster. |
| `content` | string | Lesson body. Markdown allowed. Writers SHOULD keep `content` under 4 KiB; readers MUST accept up to 64 KiB. |
| `pain` | number | 0.0–10.0. Severity of the moment that produced this entry. See rubric below. |
| `importance` | number | 0.0–10.0. Strategic weight. See rubric below. |
| `pinned` | boolean | Default `false`. MAY be set to `true` by any writer to indicate the event MUST NOT be pruned. The dream cycle MUST set `pinned: true` on events cited by a promoted lesson, and MUST NOT unset a `pinned` value set by another writer. |

**Optional fields**

| Field | Type | Notes |
|---|---|---|
| `client_dedup_key` | string | Optional idempotency key. Implementations MAY use it to drop a repeat of the same learning. The reference implementation accepts it per request (MCP `append_node`, or `POST /api/v1/learn`'s `client_dedup_key` field or `X-Client-Dedup-Key` header) and does not write it into the JSONL line. It drops an append only when both the key and the learning match an earlier one; the same key with new content is a new record. The drop lasts as long as that project's writer keeps it in memory: a restart or an idle eviction forgets the key. |

`recurrence` is **not** an event field. For recall it is derived from the store: the number of live events whose `skill_action` equals the candidate's or extends it with `::`. Promotion uses its own windowed count.

**Pain and importance rubric (informative).** The 0.0–10.0 ranges are intentionally open. A starting rubric:

- Routine success: ≈ 2
- Recoverable failure: ≈ 5
- Hard failure: ≈ 7
- Constraint violation, security-relevant: ≈ 8–10

Implementations MAY adopt any rubric provided it is documented in the implementation's README.

**Forward compatibility.** Writers MAY include additional fields beyond those specified above and SHOULD prefix experimental field names with `x_` (lowercase). Readers MUST ignore unknown fields and MUST NOT halt on their presence.

**Corrupt input.** Readers MUST skip JSONL lines that fail schema validation and SHOULD log the line number and reason. Readers MUST NOT halt on the first invalid line.

**Secret redaction.** Writers SHOULD redact obvious secrets (high-entropy strings matching common token patterns, such as API keys and access tokens) from `content` before append. The spec does not mandate a redaction algorithm.

## Salience formula

Recall ranks results by:

```
salience    = exp(-age_days / 14) * (pain / 10) * (importance / 10) * (1 + ln(1 + d(recurrence)))
final_score = bm25 * salience

d(0) = 0
d(r) = 1.5 - 0.5 / r    for r >= 1
```

The factor-by-factor derivation and lineage of this formula live in [`docs/salience.md`](docs/salience.md).

`bm25` is the standard full-text relevance score for the query against `content`. `age_days` is derived from `timestamp` at query time; salience MUST NOT be pre-computed and stored, because the decay term changes continuously. `recurrence` is the number of live events whose `skill_action` equals the candidate's or extends it with `::`.¹ `d` saturates, so recurrence adds at most 13.2% over a one-off event, however many events share the key.

## Dream cycle

The *dream cycle* is the consolidation pass that turns `episodic/` into `semantic/`. Inputs: the JSONL log plus per-cluster recurrence counts.

```mermaid
flowchart TD
    A[Read AGENT_LEARNINGS.jsonl] --> B[Cluster by skill_action prefix]
    B --> R[Write recurrence_counts.json]
    R --> C{deepest prefix recurrence ≥ threshold?}
    C -->|yes| D[Promote to LESSONS.md and pin exemplars]
    C -->|no| E[Remove LESSONS.md if present]
    D --> G[Decay pruner]
    E --> G
    G --> H[Archive stale unpinned to snapshots/]
    H --> J["stage outputs → commit (redo WAL) → apply"]
```

**Promotion.** A cluster is promoted when its recurrence is at least an implementation-defined threshold over a recent window. The reference implementation uses ≥ 3 unclaimed events in a 30-day window, and ranks promoted clusters by summed salience, then event count, then newest event, then key ascending. (Earlier text also named a 7-day window. Every event in 7 days is also in 30, so it never changed a result; this is a v0.2 clarification.)

**Output format.** The dream cycle writes to `semantic/LESSONS.md`. The file MUST begin with a YAML frontmatter block followed by one lesson block per promoted cluster:

```
---
last_updated: "<ISO 8601 timestamp>"
prompt_version: "<string>"
cluster_key: "<skill_action>"
---
<!-- dreamd:lesson id="<id>" cluster="<skill_action>" -->
<lesson body>
<!-- /dreamd:lesson -->
```

The frontmatter block MUST contain `last_updated` (ISO 8601 UTC timestamp of the cycle run), `prompt_version` (implementation-defined; use `"deterministic-only"` for the network-free fallback), and `cluster_key` (the promoted cluster's full `skill_action` string). A writer MAY additionally emit `citations`: the episodic `id` values the lesson was composed from, space-separated inside a single quoted scalar (`citations: "evt_… evt_…"`). Readers MUST tolerate its absence, and a reader that does not recognize it ignores it like any other unknown field. The `<!-- dreamd:lesson -->` opening tag MUST carry an `id` attribute set to the exemplar event's `id` and a `cluster` attribute set to the cluster's full `skill_action` string. The closing `<!-- /dreamd:lesson -->` tag MUST appear on its own line immediately after the lesson body. A body line that is zero or more `\` followed by exactly `<!-- /dreamd:lesson -->` MUST be written with one more leading `\`, and a reader MUST remove one leading `\` from such a line. No other body line is changed. A body therefore cannot end its block or open another, and every body reads back byte for byte. Implementations MAY emit multiple lesson blocks (one per promoted cluster) separated by blank lines.

**Several lesson clusters (draft, not in v0.2).** A file MAY hold several *sections*, one per lesson cluster. Each section is a frontmatter block as above, then that cluster's lesson blocks; the next section starts at the next line that is exactly `---` outside a lesson block. Each section's `cluster_key` MUST differ from every other section's, and each of its lesson blocks MUST carry its own section's cluster in `cluster`. A file of one section is the shape above, byte for byte. In the reference implementation, `lesson_clusters` in `config.toml` sets how many sections a cycle writes (default 1), and it never picks a cluster whose key is under or above one it already picked.

**Retirement.** If a cycle promotes no cluster, `semantic/LESSONS.md` MUST be absent when the cycle returns: an implementation MUST NOT write an empty-frontmatter placeholder, and MUST remove a file left by an earlier promoting cycle. Removing the lesson MUST NOT unpin the exemplar events it cited — retirement discards the derived document, not the source events.

**Distillation modes.** An implementation MAY use an LLM to author the lesson body. An implementation MUST also support a deterministic, network-free fallback. In deterministic mode the reference implementation writes **one** lesson per lesson cluster, one cluster by default: the `content` of the exemplar from the highest-`salience_sum` promoted cluster. The exemplar is the event with highest query-time salience, then highest `pain`, then highest `importance`, then lowest `id`. Implementations MAY use richer deterministic strategies (extractive summarization, template merging) provided they remain pure functions of the input.

**Idempotency.** The lesson body, `cluster_key`, `prompt_version`, and lesson id are a function of the input, including `pinned` state set by previous runs. `last_updated` is the timestamp of the cycle run, so two runs are not byte-identical. At a fixed clock the deterministic body matches. Two consecutive no-promotion cycles over the same input MUST agree on absence: the first leaves the file absent (removing one if present) and the second is a no-op.

**Pruning.** An implementation MAY archive unpinned episodic events. The reference implementation archives an event when it is unpinned and older than 90 days. It also evaluates a salience floor of 2.0, which does not currently spare any event the age gate would archive, because past 90 days the recency term alone sits below that floor. Archived events MUST be moved to the implementation's hidden subfolder (e.g., `.<impl>/snapshots/`), never deleted. Pinned events MUST NOT be pruned. An event whose `id` appears on more than one line is pinned when any of those lines is, and none of its lines is pruned.

## Concurrency and file operations

Each JSONL line MUST be written in a single call and MUST end with a single `\n`. The reference implementation is single-writer. It runs torn-tail recovery on a plain read/write handle, closes it, then appends through a handle opened with `O_APPEND`; on POSIX it reopens the file when the file's device, inode or length changes between its appends. A second writer is outside that contract. An implementation that allows concurrent appends MUST use OS-atomic append (`O_APPEND` on POSIX, or the equivalent on Windows).

The spec does not require file locking. Implementations that need stronger guarantees MAY layer locking on top, but lock files MUST live under the implementation's hidden subfolder (`.<impl>/`) and MUST NOT block readers that ignore them.

Implementations that maintain derived indexes MUST tolerate out-of-band edits to `episodic/AGENT_LEARNINGS.jsonl` (e.g., a `git pull` brings in new events). The recommended pattern is mtime-watching or content hashing; the spec does not mandate a mechanism.

## Scope

**In scope.** Folder layout, node schema, salience formula, dream-cycle contract.

**Out of scope.** Which LLM (or none) is used; how content is indexed; whether there is a long-running daemon; transport (stdio, HTTP, Unix socket, [MCP](https://modelcontextprotocol.io/)); service lifecycle; authentication. Implementations are free to differ on all of these.

## Versioning

This SPEC is **v0.2**. v0.1 was the first stable spec revision for the `.agent/` on-disk contract.

**Frozen for v0.2:** folder layout, episodic node schema (`schema_version` `"1.0.0"`), salience formula, and dream-cycle output shape. Breaking changes to any of these require SPEC v0.3+ and a documented migration path.

**Migration from v0.1.** v0.2 changes one thing: the salience formula applies `d` to `recurrence`. Nothing on disk changes. `schema_version` stays `"1.0.0"`, and a v0.1 `.agent/` folder is a valid v0.2 folder with no rewrite. Salience is computed at query time, so scores and order change at the next recall.

**Clarified in v0.2.** The escape for a body line that matches the closing tag (see "Dream cycle") was added without a version change. Nothing on disk needs a rewrite. A reader that predates it shows the extra `\` and does not fail.

**May evolve in patch releases without a schema bump:** implementation-defined dream-cycle thresholds (promotion, decay, pruning), and informative pain/importance rubrics — provided existing `.agent/` folders remain readable by conformant readers.

SPEC **v1.0** is the long-term stability promise: after v1.0, `schema_version` follows semver and any breaking on-disk change requires a documented migration path.

**Migration ownership.** Migrations are the writer's responsibility. A writer encountering a lower-versioned log MAY rewrite the file in place, but MUST preserve every original `id`, `timestamp`, and `pinned` value.

**Proposing changes.** Open a GitHub issue with the prefix `[RFC]` on the reference implementation.

## Reference implementation

[`dreamd`](https://github.com/botzrDev/dreamd) — a local-first, single-binary tool that implements this spec via MCP, CLI, and an optional dream-cycle service. Other implementations are welcome and intended; `.agent/` is a contract, not a product.

---

¹ The shape — exponential decay, multiplicative pain × importance, log-scaled recurrence — follows the activation function in [ACT-R](http://act-r.psy.cmu.edu/about/) and the memory-stream retrieval used in [Park et al., *Generative Agents* (2023)](https://arxiv.org/abs/2304.03442). The saturating `d` is dreamd's own.

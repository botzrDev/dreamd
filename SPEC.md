# `.agent/` — Portable Memory for AI Coding Agents

**Status:** v0.3 draft · 2026-12-16 (v0.2 · 2026-11-06 is the current stable revision)

Sections marked *(v0.3 draft)* are new in this draft. Nothing in them changes a v0.2 byte on disk: `schema_version` stays `"1.0.0"`, every new episodic field is an `x_` field that a v0.2 reader ignores, and every new file sits where a v0.2 reader never looks.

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
  captures/     # (v0.3 draft) Local, gitignored. Captured source bytes and the records that name them. See "Observation store and blobs".
```

All text files MUST be UTF-8. `.agent/` is checked into the project's repo. Implementations MAY keep derived state (indexes, snapshots, write-ahead logs) under a hidden subfolder such as `.<impl>/`; such state MUST be `.gitignore`d. `captures/` *(v0.3 draft)* is also gitignored, by its own line, but it is not derived state: it holds the only copy of captured bytes, and an implementation MUST NOT treat it as a cache it may delete or rebuild.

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

## Source pointer: `x_source` *(v0.3 draft)*

`x_source` is an optional episodic field that points at the untouched source a note was written from. It is a claim for recall to check, not a fact: any writer may set it, and recall decides what it proves (see "Recall tiers"). A v0.2 reader ignores it under the forward-compatibility rule above.

There are two kinds of pointer.

**Code.** A span of a file in a commit of the project's git repository.

```json
{
  "schema_version": "1.0.0",
  "id": "evt_01JFD3K7Q2W8X5V9N4M6B1C0ZA",
  "timestamp": "2026-12-16T18:04:00Z",
  "source_harness": "claude-code",
  "skill_action": "rust::http::port",
  "content": "The dev server listens on port 8081, set in server.rs.",
  "pain": 3.0,
  "importance": 6.0,
  "pinned": false,
  "x_source": {
    "kind": "code",
    "commit": "4f2b8c1d9e7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c",
    "path": "crates/app/src/server.rs",
    "lines": "41-43",
    "sha256": "<64 lowercase hex>"
  }
}
```

| Field | Type | Rule |
|---|---|---|
| `kind` | string | `"code"`. |
| `commit` | string | The commit's full object id in lowercase hex: 40 characters in a SHA-1 repository, 64 in a SHA-256 one. Writers MUST NOT abbreviate. |
| `path` | string | Relative to the repository root, `/` between segments, no leading `/`, no empty, `.` or `..` segment, no `\`. Byte for byte as the commit's tree stores it. Readers do not normalise it again: a path that does not match exactly does not resolve. |
| `lines` | string | `"<start>-<end>"`: 1-based, inclusive, `start <= end`, decimal with no leading zeros. One line is `"7-7"`. |
| `sha256` | string | Lowercase hex SHA-256 of the exact bytes of lines `start` to `end` as the commit stores them, each with its own terminator (`\n` or `\r\n`, as stored). A last line with no final newline has none. No line-ending or encoding change is made before hashing. |

**Uncommitted edits.** A writer MUST NOT write a code pointer to a span whose bytes differ from the commit it names, such as a file with unstaged or staged changes. It captures the span's bytes as an observation of kind `span` and writes a blob pointer to that blob instead, which resolves only where the blob is.

**Blob.** Bytes in the local blob store (see "Observation store and blobs"), whole or a span of lines.

```json
"x_source": {
  "kind": "blob",
  "sha256": "<64 lowercase hex>",
  "lines": "120-180"
}
```

| Field | Type | Rule |
|---|---|---|
| `kind` | string | `"blob"`. |
| `sha256` | string | The blob's name: lowercase hex SHA-256 of its whole content. |
| `lines` | string | Optional. The span the note relies on, in the format above. Absent means the whole blob. |

**Size.** `x_source` MUST serialize to at most 512 bytes. In the reference implementation it counts toward the 4 KiB line cap, so a note with a pointer keeps about 3.5 KiB for `content`.

**Bad pointers.** An `x_source` that is not an object, has an unknown `kind`, or breaks a rule above does not resolve. Readers MUST load the event anyway and MUST NOT skip the line for it.

## Observation store and blobs *(v0.3 draft)*

Captured content (tool output, diffs, transcript spans) is kept apart from agent notes, in an append-only observation store with a content-addressed blob directory beside it. Observations never enter clustering, recurrence, salience or decay, and the episodic log never holds them.

```
.agent/captures/
  OBSERVATIONS.jsonl                 # one record per capture, append-only
  blobs/sha256/<2 hex>/<62 hex>      # captured bytes, named by their SHA-256
```

`captures/` is local to the machine that captured, and MUST be gitignored, by its own line (`/.agent/captures/`). In the reference implementation `dreamd init` and `dreamd setup` write that line, and capture also writes `captures/.gitignore` (`*`) so a store made before 1.7.0 keeps its captures out of git. It is not derived state: deleting it loses the only copy of what was captured. (`git clean -fdX` removes every ignored path, this one included.) Moving blobs to another machine is an export (1.8, not in this draft).

**Blobs.** A blob file holds the captured bytes after redaction, and its name is the SHA-256 of exactly those bytes. A blob is written once (to a temporary name in the same directory, then renamed) and never changed. Two captures of the same bytes share one blob. Every blob is named by at least one observation record. Before a reader treats a blob as source, it MUST hash the bytes it read and compare them with the name.

**Observation record.** Each line of `OBSERVATIONS.jsonl` is one JSON object, written by the same rules as an episodic line (see "Concurrency and file operations"):

```json
{
  "schema_version": "1.0.0",
  "id": "obs_01JFD3M2C8R4T6Y1V3K5N7P9QA",
  "timestamp": "2026-12-16T18:03:41Z",
  "source_harness": "claude-code",
  "kind": "tool_output",
  "label": "cargo test -p app",
  "sha256": "<64 lowercase hex>",
  "bytes": 18234,
  "redactions": 1
}
```

| Field | Type | Rule |
|---|---|---|
| `schema_version` | string | `"1.0.0"`. |
| `id` | string | `obs_` plus a 26-character ULID, assigned by the writer. Sortable by creation time like an event id. |
| `timestamp` | string | When the bytes were captured, ISO 8601 with an explicit UTC offset. |
| `source_harness` | string | As for an event. Asserted by the caller. |
| `kind` | string | `tool_output`, `diff`, `transcript`, or `span` (bytes copied from an uncommitted file for a blob pointer). Readers MUST accept a value they do not know and treat it as any other observation. |
| `label` | string | Optional. A short human description, such as the command that ran. At most 256 bytes, redacted like the blob. |
| `sha256` | string | The blob this record names. |
| `bytes` | number | The blob's length in bytes. |
| `redactions` | number | How many spans capture redaction replaced. |
| `truncated` | object | Optional. Present when the blob holds only part of the output: `by` names who cut it (a harness such as `claude-code`, or the writer's own size cap) and `original_bytes`, optional, is the full length the cutter reported. A writer MUST set it whenever it knows the bytes it stores are not the whole output. A reader that returns the observation SHOULD carry it with the hit, so a receipt is never read as the whole output. Absent for a whole capture. |

Readers MUST ignore unknown fields and MUST skip a line they cannot parse, as for the episodic log. The store is append-only: the only change to an existing line is its removal by `forget`.

**Search.** Observations are found by exact recall only; default recall never returns one. The text searched is the blob's, in line-aligned chunks of at most 4 KiB (a longer line is split at a UTF-8 boundary), so a detail deep in a long output is reachable. Each hit names the observation `id` and the chunk's `lines`. A blob that is not valid UTF-8 is not indexed.

**Capture redaction.** Before any byte is hashed or written, capture MUST run the implementation's secret redaction over the bytes and the `label`. The blob holds the redacted bytes and its hash is of them, so VERBATIM means "the captured bytes, as redacted". Capture redaction MUST NOT be turned off, including by a setting that turns off redaction of `content`. The reference implementation uses the same 14 patterns as learn ingress (`redaction.rs`): PEM private-key blocks, passwords in URLs, JSON Web Tokens, prefixed API keys (Anthropic, OpenAI and other `sk-`, Stripe live, GitHub classic and fine-grained, Slack, npm, Google, AWS access key ids), `Bearer` tokens, and assignments whose name ends in a secret word. Each match becomes `[REDACTED]`. The reference implementation refuses to capture bytes that are not valid UTF-8, since its patterns run over text. The list is not a guarantee: a secret in a shape it does not name is stored as captured.

## Recall tiers *(v0.3 draft)*

Every recall hit carries one tier: VERBATIM, CITED, REPORTED or INFERRED. The tier is computed at recall from the store as it is then, and is never stored. No field sets it: a writer that sends `x_tier` or `tier` has it ignored. A tier is reported beside the hit's trust label (which says which channel a memory came through); it does not change any score or the order of hits.

| Hit | Tier |
|---|---|
| A lesson from `semantic/` | INFERRED, always, whatever its sources' tiers |
| An observation chunk whose blob exists and hashes to its `sha256` | VERBATIM |
| An observation whose blob is missing or does not match | REPORTED |
| An event whose `x_source` resolves | CITED |
| An event with no `x_source`, or one that does not resolve | REPORTED |

**Resolving a pointer.**

- **Code.** The pointer resolves when the repository has the commit, the commit's tree has `path`, the file has at least `end` lines, and the SHA-256 of the span equals `sha256`. When the commit object is not in the repository (a squash-merged branch that was deleted, for example), the same check runs against the tree of `HEAD`'s commit. The working tree is never read. A store that is not in a git repository resolves no code pointer.
- **Blob.** The pointer resolves when `captures/blobs/` has the blob, its bytes hash to `sha256`, and the blob has at least `end` lines when `lines` is given.

**What a tier proves.** VERBATIM: the stored bytes are the captured bytes, unchanged since capture. CITED: the cited span exists and is unchanged; the note's claim is not checked against it, so a note saying "port 8080" that points at a line saying 8081 reads CITED. REPORTED: nothing was checked. INFERRED: composed from other memories by the dream cycle. Strongest first, the order is VERBATIM, CITED, REPORTED, INFERRED. A lesson is INFERRED even when every event it came from is CITED: a claim never outranks the evidence it was built from.

**Cost.** Resolving a hit costs at most one git object read and one hash of the span, or one hash of a blob. An implementation MAY cache a result keyed on the files it read (path, size and modification time), as the reference implementation already does for trust labels.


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

## Exact recall *(v0.3 draft)*

An implementation MAY offer an exact recall mode beside the default. In exact mode:

```
final_score = bm25
```

There is no salience term, so an old note with the same text match ranks with a new one. Ties are broken by `id` ascending. Exact mode searches every store recall reads: live events and lessons, events the decay pruner archived (each such hit marked `archived: true`), and observations. BM25 statistics are computed over all of them together, so scores compare across stores. An `id` found both live and archived is answered by the live copy. The default formula above is unchanged, and default recall reads neither the decay archive nor observations.

In the reference implementation the mode is `dreamd recall --exact`, `mode=exact` on `GET /api/v1/recall`, and `mode: "exact"` on MCP `search_nodes`.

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

**Pruning.** An implementation MAY archive unpinned episodic events. The reference implementation archives an event when it is unpinned and older than 90 days. It also evaluates a salience floor of 2.0, which does not currently spare any event the age gate would archive, because past 90 days the recency term alone sits below that floor. Archived events MUST be moved to the implementation's hidden subfolder (e.g., `.<impl>/snapshots/`), never deleted. *(v0.3 draft)* The decay archive is a store that recall reads (exact mode, see "Exact recall"), so `forget` MUST reach it. Decay still moves archived events out of the log: keeping the log small keeps every cycle, index open and snapshot cheap, and exact recall finds what decay moved. Pinned events MUST NOT be pruned. An event whose `id` appears on more than one line is pinned when any of those lines is, and none of its lines is pruned.

## Event lifecycle *(v0.3 draft)*

What each surface does with a record in each state. "Default" and "exact" are the two recall modes; "cycle" is clustering, recurrence and promotion in the dream cycle.

| State | Default recall | Exact recall | Cycle | Decay | `forget <id>` |
|---|---|---|---|---|---|
| Live event, unpinned | returned | returned | counted | archived once older than the implementation's age limit (reference: 90 days) | removed |
| Live event, pinned | returned | returned | counted | never archived | removed: a pin does not protect against `forget` |
| Archived event (in the decay archive) | not returned | returned, `archived: true` | not counted | not archived again | removed from the archive, reported as removed |
| Forgotten event | not returned | not returned | not counted | n/a | nothing left to remove |
| Lesson in `semantic/` | returned, INFERRED | returned, INFERRED | rewritten by each cycle | never archived | a lesson built from the forgotten event is unlinked or loses that citation |
| Observation | not returned | returned, VERBATIM or REPORTED | not counted | never archived | its record removed; its blob deleted when no other record names it |

States that need `x_supersedes`, `x_valid_from` and `x_valid_to` (superseded, not yet valid, no longer valid) are not in this draft.

## Forget *(v0.3 draft)*

**The rule.** After `forget <id>` returns, no store that recall reads returns `<id>` in any mode: the live log and index, the decay archive, the observation store, and the blob text index. A tool that reports a forget (the reference implementation's receipt) MUST name each place it could not clean that may still hold the record's bytes: git history, other clones, snapshot or backup copies it did not rewrite, and exported bundles.

**Observations.** Forgetting an `obs_` id removes its line from `OBSERVATIONS.jsonl` (the one rewrite the store allows, made through the same stage-and-commit path as the log) and its chunks from the index. Its blob is deleted when no remaining observation names the same `sha256`; otherwise the blob stays, and the receipt says so.

**Pointers to forgotten bytes.** Forgetting an observation or deleting a blob does not forget the notes that point at it. Their pointers stop resolving, so those notes read REPORTED from the next recall on. To remove such a note, forget its own `id`.

**Testable form.** For any store and any `<id>` it holds: run `forget <id>`; then default recall and exact recall for any query return no hit whose `id` is `<id>`, and an observation's blob is present only if another live record still names it.

## Concurrency and file operations

Each JSONL line MUST be written in a single call and MUST end with a single `\n`. The reference implementation is single-writer. It runs torn-tail recovery on a plain read/write handle, closes it, then appends through a handle opened with `O_APPEND`; on POSIX it reopens the file when the file's device, inode or length changes between its appends. A second writer is outside that contract. An implementation that allows concurrent appends MUST use OS-atomic append (`O_APPEND` on POSIX, or the equivalent on Windows).

The spec does not require file locking. Implementations that need stronger guarantees MAY layer locking on top, but lock files MUST live under the implementation's hidden subfolder (`.<impl>/`) and MUST NOT block readers that ignore them.

Implementations that maintain derived indexes MUST tolerate out-of-band edits to `episodic/AGENT_LEARNINGS.jsonl` (e.g., a `git pull` brings in new events). The recommended pattern is mtime-watching or content hashing; the spec does not mandate a mechanism.

## Scope

**In scope.** Folder layout, node schema, salience formula, dream-cycle contract. In the v0.3 draft also: the `x_source` pointer, the observation store and blob directory, capture redaction, recall tiers, exact recall, the event lifecycle, and the forget rule.

**Out of scope.** Which LLM (or none) is used; how content is indexed; whether there is a long-running daemon; transport (stdio, HTTP, Unix socket, [MCP](https://modelcontextprotocol.io/)); service lifecycle; authentication. Implementations are free to differ on all of these.

## Versioning

This SPEC is **v0.2**, with a **v0.3 draft** in the sections marked *(v0.3 draft)*. v0.1 was the first stable spec revision for the `.agent/` on-disk contract.

**v0.3 draft.** Additive only. `schema_version` stays `"1.0.0"`. The new episodic field is `x_source`, an `x_` field a v0.2 reader ignores. The new files live in `captures/`, which a v0.2 reader never opens. A v0.2 folder is a valid v0.3 folder with no rewrite, and a v0.3 folder read by a v0.2 reader loses only the new sections' behaviour: no tiers, no observations, no pointer checks. Fixtures for every new field and record are in [`tests/fixtures/spec-v0.3/`](tests/fixtures/spec-v0.3/), and a test loads each one through the v0.2 reader. Promoting `x_source` to an unprefixed field is a 2.0 question. `x_valid_from`, `x_valid_to` and `x_supersedes` come in a later draft.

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

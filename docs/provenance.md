# Provenance ledger format (`provenance/1.0`)

**Status: recording, a library check, signed stored roots, a signed forget receipt, `dreamd forget`, the membership proof (`dreamd proof`), an offline verifier (`dreamd verify`, DMD-128) and the audit bundle (`dreamd audit export`, DMD-144) are implemented.** dreamd appends `lesson_citation`, `index_doc`, and `recurrence` edges to the ledger (BZR-155). `provenance::verify` in `dreamd-core` (BZR-148) recomputes the Merkle root from the well-formed lines and lists orphan edges, missing lesson and recurrence edges, and corrupt line numbers; it only reads, and it does not rewrite the file. Every dream cycle and `dreamd forget` commit stores the ledger's root in `provenance/roots.jsonl` (DMD-125), signed with the user's provenance key (DMD-38, see [Signatures](#signatures)). `dreamd doctor --provenance` prints the `provenance::verify` report, compares the ledger with every stored root and checks each root's signature (`provenance::verify_roots`), and does not rewrite either file. `dreamd doctor --repair` rebuilds the Tantivy index and does not touch the ledger. Ledger repair is not implemented. `forget::cascade` in `dreamd-core` (BZR-158) removes one event from the live JSONL and leaves existing ledger lines in place, so the forgotten id's old edge stays and `verify` reports it as an orphan (`doctor --provenance` prints an orphan whose id has a removal record as `forgotten`, not as a fault; see [The forgotten id stays in the ledger](#the-forgotten-id-stays-in-the-ledger)); `dreamd forget <id>` removes one event through `forget::cascade`, along with the copies dreamd keeps of it under `.agent/`, and refuses while a daemon is live. It does not rewrite git history; it reports the commits that hold the event. `--dry-run` writes nothing. Every forget that cleared anything appends a signed removal record to `provenance/removals.jsonl` (DMD-143), with or without `--proof`. `--proof <path>` writes a signed `forget-receipt/1.2` file (event id, lesson effect, recomputed root, the orphan edges whose `from` is that id, the places cleared and remaining, and a `signature`). That receipt is not the membership proof in the Proof object section below. `dreamd proof <id>` writes that proof: the event id's path to the newest stored root that still matches the ledger, with a copy of that signed root line. `dreamd verify` checks proofs, receipts and a copy of the provenance files offline, with no key file and no project ([`dreamd verify`](#dreamd-verify)). `embedding` edges are not implemented. This format is not part of the v0.2 `.agent/` contract in `SPEC.md`. It is not `.agent/.dreamd/snapshots/` (decay archives) and not `.agent/.dreamd/branches/` (branch objects and refs; see [`branching.md`](./branching.md)).

This page specifies how dreamd records which derived artifacts each episodic event feeds, how that set is committed to with a Merkle root, how one event's membership is proved under a signed stored root, and how a verifier checks all of it. `dreamd forget --proof` writes the forget receipt named in the status paragraph; `dreamd proof` writes the Proof object below.

### Implementation status

| Part of this page | In the tree |
|---|---|
| Edge records (`lesson_citation`, `index_doc`, `recurrence`) | Written (`dreamd-core::provenance`). `index_doc` edges are appended after every indexer commit: for a live batch, and for every log id a coverage pass covers (at open and on resync). One appender per process and project writes the file. It opens the file with `O_APPEND`, and a torn final line is cut when the project writer lock is taken. `lesson_citation` and `recurrence` edges come from the plan of a dream cycle that writes or keeps a `LESSONS.md`, or of a `dreamd forget`. The plan's redo WAL carries them, and its commit appends them after the renames, so a rolled-forward cycle appends the same edges. A `(kind, from, to)` triple already in the file is not appended twice: the appender reads the file's triples once, at its first append, and keeps them. The file does not exist until the first edge. |
| `embedding` edge kind | Reserved. Nothing writes it, and the checker counts such a line as corrupt. |
| Merkle root | Recomputed on demand by `dreamd doctor --provenance` and `dreamd forget --proof`. |
| Stored roots (`provenance-root/1.3`) | Written and signed. Each dream cycle or `dreamd forget` commit appends the ledger's current root to `roots.jsonl`, after it appends its edges, signed with the provenance key; see [Stored roots](#stored-roots). `dreamd doctor --provenance` reports a ledger that no longer matches a stored root, and a root whose signature is missing or does not verify. dreamd before DMD-38 wrote unsigned `provenance-root/1.0` lines, and dreamd 1.4.5 to 1.5 wrote `provenance-root/1.1` lines with no label keys, and main before DMD-129 wrote `provenance-root/1.2` lines with no review keys; all are still read. |
| Label evidence (`label/1.0`) | Written since 1.6.0. One line per event in `labels.jsonl`, recorded when the event is written; see [Label evidence](#label-evidence). Checked by `dreamd doctor --trust` and `dreamd verify`, and copied by `dreamd audit export` (DMD-252, since 1.6.0). |
| `lesson_input` edges | Written since 1.6.0 (DMD-251). One per input a dream cycle used for a lesson it wrote, tagged with the cycle's `cycle_id`; see [Edge records](#edge-records). Covered by the stored root's bytes, not Merkle leaves. |
| Trust labels at recall | Computed since 1.6.0 (DMD-251). Every recall hit and `blame` row carries a `trust` object, computed on read and never stored; see [Trust labels at recall](#trust-labels-at-recall). |
| Observers, depth and relayed | Computed since 1.6.0 (DMD-254). Every `trust` object lists its observers, depth from an observation and whether a registered caller's hit was relayed; `doctor --trust` lists lessons resting on one observer. Report only; see [Shared memory](#shared-memory-observers-depth-and-relayed). |
| Lesson review decisions (`review/1.0`) | Written since 1.6.0 (DMD-129). Only while a project switches the opt-in review on: a dream cycle holds a lesson below `trust.review_min` in `.agent/held/` instead of promoting it, and each decision appends a line to `review.jsonl`, covered by the stored roots. Checked by `dreamd doctor --trust` and `dreamd verify`, and copied by `dreamd audit export`. `dreamd review release` promotes a held lesson with a `released` line signed by the provenance key (the endorsement for that exact body), and `dreamd review reject` rejects it for good. While the review is on or any lesson is held, recall (HTTP, MCP `search_nodes`) carries `withheld: {count, reason}`, and `dreamd recall` prints the count on stderr. See [Lesson review](#lesson-review). |
| Removal records (`removal/1.1`) | Written. One signed line per `dreamd forget` that cleared anything, `--proof` or not; see [Removal records](#removal-records). `dreamd doctor --provenance` lists them. dreamd 1.4.5 to 1.5 wrote `removal/1.0` lines with no label keys; they are still read. |
| Provenance key and signatures | Written. One Ed25519 key per user in `~/.agent/provenance_key.json`; see [Signatures](#signatures). |
| Proof object (`provenance-proof/1.0`) | Written by `dreamd proof`: the event's audit path to a stored root, and a copy of that signed root line. See [Proof object](#proof-object). |
| Verification procedure | Implemented in `dreamd verify`, offline. It checks proofs, forget receipts, and a copied store's ledger, stored roots and removal records against each other. See [Verification](#verification). A standalone verifier crate and a WASM build are not shipped. |
| Audit bundle (`audit-bundle/1.0`) | Written by `dreamd audit export`: copies of the provenance files (`labels.jsonl` and `review.jsonl` too, since 1.6.0), any forget receipts named, a README for the auditor, and a signed manifest of every file's hash. Checked by `dreamd verify --bundle`. See [Audit bundle](#audit-bundle). |
| Forget receipt (`forget-receipt/1.2`) | Written by `dreamd forget --proof` and signed with the provenance key. It is a different file from the Proof object, described under [Commands](#commands) below. dreamd 1.4 and earlier wrote `forget-receipt/1.0`, and the 1.4.5 target wrote an unsigned `forget-receipt/1.1`; 1.2 keeps both sets of keys. |
| Ledger repair | Not implemented. No command rewrites or truncates complete ledger lines. |

**Why this format also matters beyond forgetting.** The ledger records which derived artifacts each event feeds. The same edges carry the trust label: evidence recorded per event when it is written, joined along these edges at recall (see [Label evidence](#label-evidence) and [Trust labels at recall](#trust-labels-at-recall), since 1.6.0). Two consumers read the label, both opt-in: the lesson review holds a lesson below a threshold for a person ([Lesson review](#lesson-review)), and a recall can ask for a minimum label ([Minimum trust on recall](#minimum-trust-on-recall)). No write is ever refused for a label. A rule that refuses an effect built on data below its label is direction for 2.0, not shipped (see `ROADMAP.md`, "Direction: provenance and trust").

Conformance keywords (MUST, SHOULD, MAY, MUST NOT) are used per [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119), same as [`SPEC.md`](../SPEC.md).

## Where it lives

The ledger lives under `<project>/.agent/.dreamd/provenance/`. `.dreamd/` is already gitignored ([`SPEC.md` §Folder layout](../SPEC.md#folder-layout); `dreamd init` writes the rule), so this tree is gitignored too.

The ledger MUST NOT live under `.agent/.dreamd/snapshots/`, which is the decay archive (`<YYYY-MM-DD>.jsonl`). It MUST NOT live under `.agent/.dreamd/branches/`, which holds the branch objects and refs in [`branching.md`](./branching.md).

```
<project>/.agent/.dreamd/provenance/
  ledger.jsonl
  roots.jsonl
  removals.jsonl
```

## Edge records

Edges are append-only lines in `provenance/ledger.jsonl`. A writer MUST NOT rewrite or reorder existing lines. Each line is compact UTF-8 JSON (no insignificant whitespace), terminated by exactly one `\n`, with keys in this order:

```json
{"schema_version":"provenance/1.0","kind":"lesson_citation","from":"evt_01ARZ3NDEKTSV4RRFFQ69G5FAV","to":"lsn_<lesson id>"}
```

- `schema_version` MUST be exactly `provenance/1.0`. It is not the episodic record token `"1.0.0"` and not the daemon state token `"1.0"`.
- `from` MUST be an episodic event id (`evt_` + 26 Crockford base32 characters).
- `kind` MUST be one of the values below.

| `kind` | `from` | `to` | When |
|---|---|---|---|
| `lesson_citation` | event id | `lsn_` + the lesson id | the lesson's `citations` list names that event |
| `index_doc` | event id | the Tantivy `event_id` of that episodic document, which is the same string as `from` | the document is in the index |
| `recurrence` | the lesson's exemplar event id | `skill_action` cluster key | one edge for the exemplar, not one edge per event in the count |
| `lesson_input` | event id, or `lsn_` + a lesson id | `lsn_` + the lesson id | a dream cycle used `from` to write the lesson (DMD-251). The line has a fifth key, `cycle_id`. |
| `embedding` | — | — | reserved. A writer MUST NOT emit this kind. Vectors are not part of this format's implemented set. |

Notes on each kind:

- **`lesson_citation`** names the file-level `citations` field that `LESSONS.md` frontmatter already carries ([`SPEC.md`](../SPEC.md), [schemas digest](./spec/schemas.md)). This format adds no lesson schema. The lesson id is the `id` attribute on the `<!-- dreamd:lesson -->` tag, which is the exemplar event's id.
- **`recurrence`** mirrors `semantic/recurrence_counts.json`, which maps a `skill_action` cluster key to a count. The count is a property of the cluster, so the ledger records one edge from the exemplar to the key. A writer MUST NOT emit one `recurrence` edge per event that contributed to the count.
- **`lesson_input`** (DMD-251, since 1.6.0) lists every input a dream cycle used for a lesson it wrote: each member event of the cluster (the prompt carries them all), then any cited id not among them. The line's keys are the four above, then `cycle_id` (`cyc_` + a ULID whose time is the cycle's). The same `(from, to)` in a later cycle is a new line. Only the latest `cycle_id` seen for a lesson counts. A forget, a held `LESSONS.md` and a retirement write none. An edge from one lesson to another that would make a cycle among lesson inputs is refused at append: that edge is left out with a warning, the rest are written, and no event is ever refused. These lines are covered by every stored root's `ledger_sha256` but are not Merkle leaves, and `verify` does not count them as orphans or missing edges, so a forgotten or decayed input changes nothing there and a dreamd that does not know the kind (it skips it) recomputes the same root.
- A reader that meets an unknown `kind` SHOULD skip the line and continue.

A real ledger after three learns and one dream cycle that promoted the `rust::clippy` cluster:

```json
{"schema_version":"provenance/1.0","kind":"index_doc","from":"evt_01M3YEGYSZVX7594HBPM64XHR6","to":"evt_01M3YEGYSZVX7594HBPM64XHR6"}
{"schema_version":"provenance/1.0","kind":"index_doc","from":"evt_01M3YEGYTBD28RKHZKAEDN1BVD","to":"evt_01M3YEGYTBD28RKHZKAEDN1BVD"}
{"schema_version":"provenance/1.0","kind":"index_doc","from":"evt_01M3YEGYTMBJFFZDREWTC3K680","to":"evt_01M3YEGYTMBJFFZDREWTC3K680"}
{"schema_version":"provenance/1.0","kind":"lesson_citation","from":"evt_01M3YEGYSZVX7594HBPM64XHR6","to":"lsn_evt_01M3YEGYSZVX7594HBPM64XHR6"}
{"schema_version":"provenance/1.0","kind":"recurrence","from":"evt_01M3YEGYSZVX7594HBPM64XHR6","to":"rust::clippy"}
```

## Merkle root

The root commits to the set of events that have at least one edge.

1. **Leaves.** Collect every `from` value in the ledger. Remove duplicates. Sort ascending, comparing the raw strings byte by byte. Each leaf hash is the SHA-256 of that event id's UTF-8 bytes.
2. **Internal nodes.** Pair nodes left to right. A parent is `SHA-256(left || right)`, where `left` and `right` are the raw 32-byte child hashes, not their hex text.
3. **Odd node.** If a level has an odd count, the last node is promoted to the next level unchanged. It is not hashed with itself.
4. **Root.** Repeat until one node remains. The empty ledger's root is the SHA-256 of the empty byte string (`e3b0c442…b855`).

Roots and hashes are written as 64 lowercase hex characters.

The implemented checker (`provenance::verify`) takes its leaves from well-formed lines of the three written kinds only. A line that does not parse, has another `schema_version`, has kind `embedding`, or has a known kind with a malformed `from` / `to` is reported as corrupt and contributes no leaf. A line with an unknown `kind` is skipped and counted, and contributes no leaf. An orphan edge (its `from` is no longer in the live episodic log) is still a leaf.

## Stored roots

`roots.jsonl` is the root history: append-only lines, one per stored root. A writer MUST NOT rewrite or reorder existing lines. Each line is compact UTF-8 JSON terminated by one `\n`, with keys in this order:

```json
{"schema_version":"provenance-root/1.3","at":"2026-11-28T16:50:00Z","ledger_lines":5,"ledger_bytes":612,"ledger_sha256":"<64 lowercase hex>","root":"<64 lowercase hex>","removals_lines":1,"removals_bytes":402,"removals_sha256":"<64 lowercase hex>","labels_lines":7,"labels_bytes":1630,"labels_sha256":"<64 lowercase hex>","review_lines":2,"review_bytes":690,"review_sha256":"<64 lowercase hex>","signature":{"alg":"ed25519","public_key":"<64 lowercase hex>","sig":"<128 lowercase hex>"}}
```

- `schema_version` is `provenance-root/1.3`. A writer MUST NOT write `provenance-root/1.2` (the 1.3 keys without the three `review_` keys, written on main before DMD-129), `provenance-root/1.1` (without the `labels_` keys either, written by dreamd 1.4.5 to 1.5) or `provenance-root/1.0` (the same with no `signature`, written before DMD-38). A reader accepts all four. A 1.2 line with a `review_` key, a 1.1 line with a `labels_` or `review_` key, a 1.0 line with a `signature`, `removals_`, `labels_` or `review_` key, or a line of any version with any other key, is corrupt. A dreamd that writes 1.1 or 1.2 lines reads a 1.3 line as corrupt.
- `at` is when the root was stored, RFC 3339 UTC to the second. A commit uses the cycle's clock; a recovery roll-forward uses the wall clock.
- `ledger_bytes` and `ledger_lines` say how much of `ledger.jsonl` the line covers: its first `ledger_bytes` bytes, which end at a `\n` and hold `ledger_lines` complete lines. A torn final ledger line is never covered.
- `ledger_sha256` is the SHA-256 of those bytes.
- `root` is the Merkle root of those bytes, computed as above.
- `removals_lines`, `removals_bytes` and `removals_sha256` cover `removals.jsonl` the same way: its first `removals_bytes` bytes, ending at a `\n`, holding `removals_lines` complete lines, and their SHA-256. A missing file is covered as 0 bytes. The three keys are written together; a 1.1 line stored before removal records has none of them and covers nothing there. A 1.0 line never has them.
- `labels_lines`, `labels_bytes` and `labels_sha256` cover `labels.jsonl` ([Label evidence](#label-evidence)) the same way. Written together on every 1.2 line; a missing file is covered as 0 bytes. `doctor --provenance`, `doctor --trust` and `dreamd verify` check them (DMD-252, since 1.6.0).
- `review_lines`, `review_bytes` and `review_sha256` cover `review.jsonl` ([Lesson review](#lesson-review)) the same way. Written together on every 1.3 line, whether or not the review is on; a missing file is covered as 0 bytes (DMD-129, since 1.6.0).
- `signature` is the provenance key's signature over the line without it ([Signatures](#signatures)). It is absent when the writer could not read or create the key: the line is stored anyway, a warning is logged, and the cycle or forget still commits.

**When a root is stored.** Every commit of a dream cycle or `dreamd forget` (and a roll-forward of one after a crash) appends a line after it appends its ledger edges, whether or not it added any. Nothing is stored while the ledger is missing or empty, or when the last stored line already covers the same bytes, so a retried roll-forward stores one line. `index_doc` edges appended after the last stored root are covered by the next one.

**What `doctor --provenance` checks.** Every stored line, not only the last, must still describe a prefix of the ledger as it is now. Edges appended after a stored root are expected and are not faults. The ledger is read once.

| `reason=` | Meaning |
|---|---|
| `ledger_shorter` | The ledger is shorter than the bytes the stored line covers: lines were removed, or the file was truncated or deleted. |
| `bytes_changed` | The covered bytes no longer hash to `ledger_sha256`: a covered line was edited, removed, inserted or moved. Swapping two lines keeps the Merkle root (the root commits to the set of event ids) and is still caught here. |
| `root_changed` | The covered bytes match, but their Merkle root is not the stored `root`: the stored line itself was edited. Checked for the longest stored prefix that matches. |

Every signed line's signature is checked too, in file order:

| Fault | Meaning |
|---|---|
| `bad_signature` | The line carries a `signature` that does not verify over it: the line was edited after it was signed (for example, its hashes rewritten to match an edited ledger), or the signature is not valid. |
| `removals_shorter` | `removals.jsonl` is shorter than the bytes the line covers: a removal record was deleted, or the file was cut or removed. |
| `removals_changed` | The covered bytes of `removals.jsonl` no longer hash to `removals_sha256`: a removal record was edited, removed or inserted. |
| `labels_shorter` | `labels.jsonl` is shorter than the bytes the line covers: a label line was deleted, or the file was cut or removed. |
| `labels_changed` | The covered bytes of `labels.jsonl` no longer hash to `labels_sha256`: a label line was edited, removed or inserted. |
| `review_shorter` | `review.jsonl` is shorter than the bytes the line covers: a review decision was deleted, or the file was cut or removed. |
| `review_changed` | The covered bytes of `review.jsonl` no longer hash to `review_sha256`: a review decision was edited, removed or inserted. |
| `unsigned_after_signed` | A line without a `signature` comes after a signed one: a root was stored while the key could not be read, or a line was added by hand. Unsigned lines before the first signed line (written by an older dreamd) are not faults. |

A line of `roots.jsonl` that does not parse, or has another `schema_version`, is reported as `corrupt_stored_root`. An unterminated final line is a torn write: `doctor` skips it, and the next writer to take the project lock cuts it. A store with no `roots.jsonl` (no dream cycle or forget has committed since the upgrade to a dreamd that stores roots) has nothing to compare and is not a fault.

**What it does not show.** A signed root shows that the holder of that key stored it, and that neither the line nor the ledger bytes it covers changed since. It does not show that the key holder was honest: the user who owns `~/.agent/provenance_key.json` can rewrite the ledger and every line of `roots.jsonl` and sign them again, and that is not detected. Nothing is anchored off the machine. Deleting `roots.jsonl`, or cutting its last lines, removes that history without a fault. A signed receipt or root that someone else holds is the outside check.

## Removal records

`removals.jsonl` holds one line per `dreamd forget` that cleared anything, whether or not `--proof` was passed (DMD-143). A writer MUST NOT rewrite or reorder lines. Each line is compact UTF-8 JSON terminated by one `\n`, with keys in this order:

```json
{"schema_version":"removal/1.1","at":"2026-11-28T17:02:11Z","event_id":"evt_01M3YEGYTBD28RKHZKAEDN1BVD","ledger_root":"<64 lowercase hex>","receipt_sha256":"<64 lowercase hex>","label":"local_unverified","rank":20,"signature":{"alg":"ed25519","public_key":"<64 lowercase hex>","sig":"<128 lowercase hex>"}}
```

- `schema_version` is `removal/1.1`, with `label` and `rank`, or `removal/1.0` (dreamd 1.4.5 to 1.5), without them. A line with another version, a 1.1 line without both label keys, a 1.0 line with either, or a line with any other key, is corrupt. A 1.5 `dreamd verify` does not know 1.1 and reports such a line as corrupt; read new stores with the dreamd that wrote them.
- `at` is when the forget ran, RFC 3339 UTC to the second.
- `event_id` is the forgotten event's id. It is kept on purpose: the record says what was removed. A record never holds the event's content.
- `ledger_root` is the ledger's Merkle root after the forget, the receipt's `root`.
- `receipt_sha256` is the SHA-256 of the forget receipt's bytes, trailing newline included. The receipt is rendered and signed on every forget; `--proof` only decides whether it is also written to a file. A receipt someone kept can be matched to its record by this hash.
- `label` and `rank` (1.1) are the forgotten event's trust label when it was forgotten (its lowest label line, `unknown` without one). This is the cap a lesson that used the event reads, marked `stale`, until the next cycle writes the lesson again (DMD-251). It is signed with the rest of the line, so it survives restarts and cannot be raised by hand without breaking the signature.
- `signature` is as in [Signatures](#signatures). It is absent when the key could not be read or created.

**When a record is written.** After the forget's commit, index pass and rescan, `dreamd forget` renders the receipt, appends the record, and then stores a root (see [Stored roots](#stored-roots)) that covers both the ledger and the new record. So the forget leaves two stored roots: one at its commit, as every commit does, and one after the record. A crash after the commit and before the record leaves a forget with no record, and nothing reports it.

**What `doctor --provenance` checks.** It lists every record, oldest first, and checks each one:

| Fault | Meaning |
|---|---|
| `bad_signature` | The record's signature does not verify over it. |
| `unsigned_after_signed` | The record has no signature and comes after a signed one. |
| `removal_root_mismatch` | No stored root has the record's `ledger_root`. |
| `corrupt_removal` | The line is not a removal record. An unterminated final line is a torn write: `doctor` skips it, and the next writer to take the project lock cuts it. |

A record that is deleted or edited after a root covering it was stored is reported on that root as `removals_shorter` or `removals_changed`.

## Label evidence

**Since 1.6.0 (DMD-250).** `labels.jsonl` holds one line per event, written right after the event's own line is durable, by the same process and under the same project writer lock. It records the evidence the daemon observed for that write. A trust label says which channel a memory came through. It does not say that the memory is true, safe or correct. Each line is compact UTF-8 JSON terminated by one `\n`, with keys in this order:

```json
{"schema_version":"label/1.0","event_id":"evt_01M3YEGYTBD28RKHZKAEDN1BVD","at":"2026-12-04T18:00:00Z","label":"local_unverified","rank":20,"channel":"unix_socket","project_token":"ok","claimed_harness":"claude-code","content_origin":"model","trust_cap":"local_unverified","peer_pid":4242}
```

- `schema_version` is `label/1.0`.
- `event_id` is the event's id. `at` is when the line was written, RFC 3339 UTC to the second.
- `label` and `rank` are the event's label: `unknown` 0, `legacy` 10, `local_unverified` 20, `registered_client` 30, `daemon` 40. Ranks are never renumbered. A reader that does not know a label name uses `rank`.
- `channel` is what the daemon observed: `unix_socket` (the peer UID matched), `loopback_bearer` (off Unix, the bearer token matched), `in_process` (a process holding the writer lock wrote it, such as `dreamd mcp` with no daemon), `daemon` (dreamd's own code), or `migration`. The first three earn `local_unverified`, or `registered_client` when the append carried a valid, fresh registered-client MAC ([Registered clients](#registered-clients)); `daemon` earns `daemon`, and `migration` writes `legacy`.
- `project_token` is `ok` when the request carried the project's token (DMD-131), else `not_checked`. It is kept and never raises a label: every harness in the project shares the token.
- `claimed_harness` is the caller's `source_harness`, as sent. It is never checked and never raises a label.
- `content_origin` (optional) is what the caller says the content is: `user`, `model`, `tool_output`, `web`, `file` or `unknown`. Kept, never ranked.
- `trust_cap` (optional) is the caller's own cap. A caller MAY send `trust_cap` on `POST /api/v1/learn` or `append_node` to lower its label; it is always honoured and can never raise one. A name dreamd does not know reads as `unknown`.
- `peer_pid` (optional) is the peer's process id where the socket reports one. Kept for forensics; it never raises a label.
- `client_id`, `client_name`, `client_counter`, `client_check` and `harness_mismatch` (optional, DMD-253) are present only when the append was signed by a registered client; see [Registered clients](#registered-clients).

Nothing a caller sends raises a label: not `source_harness`, not an `x_trust` field, not a `label` in the body. `dreamd mcp --bind` (unauthenticated HTTP, feature builds only) caps every append it takes at `unknown`. **No write is ever refused because of a label.** An unknown `trust_cap` or `content_origin` is read as `unknown`, and a label line that cannot be written is a warning: the event is still written, and it has no label line.

**Migration.** A store written before labels has events with no line. When a dreamd opens the store under the writer lock (the daemon or an in-process `dreamd mcp`), it gives each live event with no line one `legacy` line (`channel: migration`), if the event is older than the first event labelled when it was written. A later event with no line (its line failed, or a dreamd without labels wrote it) stays unlabelled; it will read as `unknown`. `dreamd labels migrate` runs the same pass by hand, and `--dry-run` counts and writes nothing. It is idempotent and resumable and writes only `labels.jsonl`: no committed file changes, and recall output is the same before and after.

A lesson's label is not stored here or anywhere. It is computed at recall; see the next section.

**What is checked (DMD-252, since 1.6.0).** Label lines carry no signature of their own. Each signed stored root covers a prefix of `labels.jsonl` by length and SHA-256, as it covers the removal records, so a covered line that is edited or deleted is reported as `labels_changed` or `labels_shorter` by `dreamd doctor --provenance`, `dreamd doctor --trust` and `dreamd verify`, with no key file and no project. Each line must also parse as a `label/1.x` line with an event id, and a label this version knows must carry its own rank (`corrupt_label`). A label name this version does not know is not a fault: it reads by its rank. Lines appended after the newest stored root are not covered yet; the next dream cycle or forget covers them.

What a check shows: the holder of the provenance key stored these label lines, and nobody changed them since. What it does not show: that the key holder was honest. A same-user process can read `~/.agent/provenance_key.json`, write new label lines and sign a new root over them. Only a checkpoint kept outside the store (a pushed commit, a CI witness, a bundle a teammate kept) shows that. And a label says which channel a memory came through, never that it is true.

## Registered clients

**Since 1.6.0 (DMD-253).** The project token is shared by every harness in a project, so it cannot tell one agent from another. A registered client can:

```text
$ dreamd client register --name claude-code
client_registered: id=cli_3f9a0c2b7d1e4a65 name=claude-code key=/home/you/proj/.agent/.dreamd/clients/cli_3f9a0c2b7d1e4a65.key
To sign this harness's appends, start its MCP server with `--client claude-code` (or set DREAMD_CLIENT=claude-code). Signed appends are labelled registered_client.
```

- The key is 32 random bytes in `.agent/.dreamd/clients/<client_id>.key` (`client-key/1.0`, `0600` on Unix), per project and gitignored with the rest of `.agent/.dreamd/`. It is never printed. A name an active client already has is refused; revoke it first.
- `dreamd mcp --client <name>` (or the `DREAMD_CLIENT` environment variable) makes the MCP process sign every append. The signature is HMAC-SHA256 under the client's key over `dreamd-client-mac/1`, the client id, a counter and the SHA-256 of the learn body without its `client_auth` field, one per line. The counter strictly increases per client (the larger of the last plus one and the wall clock in microseconds). It travels as `client_auth: {client_id, counter, mac}` in the `POST /api/v1/learn` body, so it works the same through the daemon proxy and in process. The tool call itself cannot carry one.
- The process that writes the event checks it, under the writer lock, and records the result on the label line as `client_check`: `ok` (valid and fresh: the event reads `registered_client`), `invalid`, `replayed` (the counter is not above the client's highest accepted one), `revoked` or `unknown_client`. Anything but `ok` reads `local_unverified`, as an unsigned append does. **No append is ever refused for it.** A caller's `trust_cap` still lowers the label.
- With `ok`, `harness_mismatch` records whether the registered name differs from the append's `source_harness`. It is kept and never ranked.
- `dreamd client revoke <name|id>` appends a `revoke` line to `.agent/.dreamd/clients/clients.jsonl` (the register and revoke log, which never holds a key), then deletes the key. Appends still signed with it read `revoked`. `dreamd client list` shows every client, active and revoked.

What a valid MAC shows: the append came from a process that could read that client's key file. A same-user process can read it too, and a registered harness that was prompt-injected still writes at `registered_client`. A label says which channel a memory came through, never that it is true. Trace and remove stay the answer.

## Trust labels at recall

**Since 1.6.0 (DMD-251).** Every recall hit (`GET /api/v1/recall`, MCP `search_nodes`) and every `dreamd blame` row carries a `trust` object, computed when the hit is returned and never written to disk:

```json
"trust":{"label":"legacy","rank":10,"lowest_source":"evt_01M3YEGYTBD28RKHZKAEDN1BVD","sources":3,"observers":["local"],"depth":1,"relayed":false,"stale":false,"computed_at":"2026-12-04T18:00:00Z"}
```

- **An event** (an `evt_` hit, an index entry through its `index_doc` edge) reads its own label line while it is in the live log: the lowest label its lines name, `unknown` when it has none. An id no longer in the log reads `unknown` with `sources: 0`.
- **A lesson** (an `lsn_` hit) reads the join: the lowest label among the live events it came from, which are the `lesson_input` edges of the latest cycle that wrote it plus the citations its `LESSONS.md` section names now. An input that is itself a lesson is joined the same way; a cycle among lesson inputs (only possible by hand) reads `unknown`. `recurrence` edges carry a count, not content, and never count. With no live source the label is `unknown`. An input that decayed out of the log is left out.
- **A forgotten source** caps the label at the `label` its removal record kept and sets `stale: true`, until the next cycle writes the lesson without it. For a lesson written before `lesson_input` edges, the ledger's `lesson_citation` edges stand in for the latest cycle's inputs. A `removal/1.0` record kept no cap; the event's own label line is used, else `unknown`.
- `lowest_source` is the event that set the label (on a tie, the smallest id); `sources` is how many live events it was computed over; `computed_at` says when: labels in output are snapshots.

### Shared memory: observers, depth and relayed

**Since 1.6.0 (DMD-254).** Three more facts on every `trust` object answer the shared-memory source rules (DMD-37): an error one agent writes cannot pass as another agent's observation without that showing. They are computed at recall from the same label lines and ledger edges, never stored, and **report only: nothing is refused or hidden.**

- **`observers`**: who observed the live events the label was computed over, distinct and sorted. An event's observer is the registered client id (`cli_…`) when its label line's client MAC checked `ok` ([Registered clients](#registered-clients)). Otherwise it is `local` (a same-user channel the daemon checks, the daemon itself, or an event migrated to `legacy`) or `unknown` (no label line, or a line whose label is `unknown`, as `dreamd mcp --bind` writes). It is never the caller's `source_harness`. With several label lines for one event, the line that sets its label sets its observer. Empty with no live source.
- **`depth`**: steps of inference from an observation. An event is `0`. A lesson is 1 plus the largest depth among the sources the join counts for it (the latest cycle's `lesson_input` edges and its current `LESSONS.md` citations), so a lesson built from a lesson is `2`. A lesson met again on its own chain (a cycle, only possible by hand) adds nothing, so depth always ends.
- **`relayed`**: `true` when a registered client recalls a hit none of whose observers is itself. The agent sees that the memory came from another agent or channel, and through how many steps. With no registered caller it is always `false`. The caller is the active client named by `dreamd mcp --client <name|id>` (or `DREAMD_CLIENT`): `search_nodes` recalls as that client in process, and sends it to the daemon as `client=` on `GET /api/v1/recall`. A direct HTTP caller passes `client=<name|id>` itself. A name or id that is not an active client of the project (unknown or revoked) reads as no caller. `client=` is not proved like an append's MAC; it only marks hits for the caller that sent it, and never filters. `dreamd blame` has no caller, so its rows read `false`.

### Minimum trust on recall

**Since 1.6.0 (DMD-130).** A recall can name a minimum label: `min_trust=<label>` on `GET /api/v1/recall`, the `min_trust` argument of MCP `search_nodes` (in process and through the daemon), or `dreamd recall --min-trust <label>`. Hits whose `trust.label` ranks below it are left out. The filter runs before the top-`k` cut: the recall looks at up to 100 ranked hits and returns the first `k` that pass, in the same order as before. The body gains `"filtered": {"count": <n>, "reason": "below_min_trust", "min_trust": "<label>"}`, where `count` is how many hits were left out among those ranked above the last hit returned (or among every hit looked at, when fewer than `k` passed); `dreamd recall` prints `dreamd: filtered=<n> reason=below_min_trust min_trust=<label>` on stderr when `n` is above 0 and keeps its table.

- A lesson is filtered on its joined label, so one source below the minimum leaves the lesson out.
- The filter reads labels and changes none. It never refuses a write, and `client=` plays no part in it (it is not proved).
- When the label inputs cannot be read, every hit is left out, because none can be shown to meet the minimum. The same holds when `LESSONS.md` exists but cannot be read or parsed: a lesson's join could miss a citation below the minimum, so no hit is trusted. Without `min_trust` such a recall returns its hits as before.
- An unknown label name is refused: `400` on HTTP, `-32602` on MCP, a usage error for `dreamd recall`.
- Without a minimum, recall is unchanged: same hits, same order, no `filtered` key.

A label says which channel a memory came through, not that it is true. A minimum of `registered_client` returns memories that came from a registered client's process, which any process that can read that client's key file can be.

`dreamd doctor --trust` lists the lessons whose live sources all come from one observer ([below](#dreamd-doctor---trust)), so a team can see where one agent repeating itself looks like broad support.

**Note on recall tiers and relayed hits.** Since 1.7.0 every hit carries a tier computed at recall (VERBATIM, CITED, REPORTED, INFERRED; see [http-api.md](./http-api.md#source-tiers)). The tier does not yet look at the trust label: a relayed hit with no source of the caller's own is not capped at REPORTED. That cap is a 2.0 plan. Until then `relayed` and `depth` carry that meaning. `CITED` proves the cited lines exist unchanged at that commit, not that the note says what they say.

The join is the minimum over ranks, so it is idempotent, commutative and associative, and monotone: adding a source can only lower a label, never raise it. dreamd keeps the last computed view per project in memory and recomputes it when the log, ledger, label file, removal records or `LESSONS.md` change. With defaults, recall returns the same hits in the same order as before; only the `trust` object is added. A label never fails a recall: if its inputs cannot be read, the hits are returned without `trust` and a warning is logged.

## Lesson review

**Since 1.6.0 (DMD-129).** A team can switch on an opt-in review per project, so a lesson whose trust label is below a threshold is held for review instead of promoted into `LESSONS.md`. It is off by default: with `trust.review = "off"`, every lesson is promoted as before, no file below is written, and the cycle's output is byte for byte what it was. Labels and the review never refuse a write; only the promotion of a lesson is held. Settings: `trust.review` and `trust.review_min` in [docs/configuration.md](configuration.md#trust).

Each lesson a dream cycle writes is a candidate, keyed by its lesson id (`lsn_` + exemplar id) and the SHA-256 of its body (the cluster key and each lesson's id and text; not its time, prompt version or citations). Its label is the join of [Trust labels at recall](#trust-labels-at-recall) over the sources this cycle used for it (its `lesson_input` edges). Then:

| From | Event | To |
|---|---|---|
| Candidate | Label at or above `trust.review_min` | Promoted into `LESSONS.md` |
| Candidate | Label below it | Held for review |
| Held | Next cycle, same body, a different label | Stays held; `label_changed` |
| Held | Next cycle, a new body | Stays held: `superseded` for the old body, `held` for the new |
| Held | A source is forgotten (`dreamd forget`) | `withdrawn`; the held file is removed |
| Held | A person releases it (`dreamd review release <id> --reason <text>`) | Promoted into `LESSONS.md`; a signed `released` line is the endorsement for that body |
| Held | A person rejects it (`dreamd review reject <id> --reason <text>`) | `rejected`, final for that body; the held file is removed |
| Candidate | Same lesson and body as a valid endorsement | Promoted, whatever its label |
| Candidate | Same lesson and body as a rejection | Left out: not promoted and not held again |

A rising label never releases a held lesson by itself, and neither does a new body. Only a person does. The default threshold is `legacy`, so switching the review on in an existing store holds only `unknown` lessons.

**Release and reject.** `dreamd review release <id> --reason <text>` needs the provenance key ([Signatures](#signatures)) and writes nothing without it. In one stage it adds the held section to `LESSONS.md` (in place of a section for the same lesson or cluster), removes the held file, appends a lesson history `started` line, and appends a `released` line signed with the key. That signed line is the endorsement: it records a person's decision for that exact body hash, and later cycles promote the same body whatever its label. It does not change the label, which recall still shows. Any edit to the body gives a new hash the endorsement does not cover, so the next cycle holds the new body again. The release then refreshes the recall index, moves the git baseline so the next cycle does not read the release as a hand edit of `LESSONS.md`, and commits `LESSONS.md` as `dreamd: release lesson <id>` through the same gates as a cycle's commit. `dreamd review reject <id> --reason <text>` removes the held file and appends a `rejected` line, signed when the key loads; later cycles neither promote nor hold that body again, and a new body for the lesson is a new candidate. Both refuse while the daemon is live, take the project writer lock, and refuse with nothing written when the id is not held now or the held file was edited since it was held (a decision covers only the body that was held). Both work whether or not the review is on now; with the review off, every lesson is promoted as before, rejected or not.

**Held lessons** live in `.agent/held/<lesson id>.md`, one file each, in the `LESSONS.md` section format. The folder is outside `.agent/.dreamd/`, so git tracks it and a review can happen in a pull request; dreamd's own cycle commit (which commits `LESSONS.md` and the log) does not add it, so commit it yourself. A held lesson is not indexed and not served. Its events are pinned and its ledger edges are written as for a promoted lesson, so it is traced and a forget reaches it. `dreamd review list` prints the lessons held now.

**Decisions** append to `.agent/.dreamd/provenance/review.jsonl`, one compact JSON line each, staged with the dream cycle or forget that made them, so they commit with it or not at all, under the writer lock:

```json
{"schema_version":"review/1.0","at":"2026-12-08T13:00:00Z","decision":"held","lesson_id":"lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FA0","body_sha256":"<64 lowercase hex>","cluster_key":"rust::clippy","label":"unknown","rank":0,"review_min":"legacy","min_rank":10,"cycle_id":"cyc_01JEXAMPLE0000000000000000"}
{"schema_version":"review/1.0","at":"2026-12-08T13:00:00Z","decision":"cycle","review_min":"legacy","min_rank":10,"cycle_id":"cyc_01JEXAMPLE0000000000000000","promoted":0,"held":1}
```

- `decision` is `held`, `promoted` (written when a lesson's body or label differs from its last `promoted` line), `label_changed`, `superseded`, `withdrawn` (with `source`, the forgotten event), `released` or `rejected` (each with `reason`, the person's words, and `signature` as the last key) or `cycle` (one per cycle with candidates: how many it promoted and held). `label` and `rank` are the lesson's label at the decision; `review_min` and `min_rank` the threshold in force.
- A `released` line is signed over the line without its `signature` key, as a forget receipt is ([Signatures](#signatures)). One with no signature, or one that does not verify, ends the hold but endorses nothing: the next cycle holds that body again, and `dreamd doctor --trust` reports it as `unsigned_release`, a fault.
- Lines hold ids, hashes, labels and reasons, never a lesson body. Apart from `released` and `rejected` they are not signed: each stored root covers a prefix of the file, as it covers `labels.jsonl` ([Stored roots](#stored-roots)), so a covered line that is edited or deleted is `review_changed` or `review_shorter`. A line that does not parse is `corrupt_review`. A reader skips an unknown key or decision.

**On recall.** Held lessons are never indexed, so they are never served. They are counted, never hidden silently: while the review is on, or while any lesson is held (the review may have been switched off since), every recall body (`GET /api/v1/recall`, MCP `search_nodes`) carries `"withheld": {"count": <n>, "reason": "held_for_review"}`, where `count` is every lesson held for review now, not only ones that match the query. `dreamd recall` keeps its table and prints `dreamd: withheld=<n> reason=held_for_review: …` on stderr when `n` is above 0. A project that never switched the review on gets no `withheld` key. A recall with a minimum label counts what it left out under its own key, `filtered` ([Minimum trust on recall](#minimum-trust-on-recall)).

Note for 2.0: the review is the first consumer of the one-gate design (DMD-36). Once that gate exists, the hold should route through it. There is no gate code yet.

## Signatures

**The key.** One Ed25519 key per user, in the daemon home: `~/.agent/provenance_key.json`. It is never under a project's `.agent/`, so it is never in git, in a branch object or in a copy of the store. It is not the bearer token in `~/.agent/auth.json`. The first signature creates it, if `~/.agent/` exists (`dreamd init` creates that folder; signing never does, and without it records are written unsigned with a warning): 32 random bytes from the operating system, written to a temporary file readable by its owner only (mode `0600` on Unix), synced, then linked into place, so two processes that race keep the one that landed first. The file is one line of compact JSON:

```json
{"schema_version":"provenance-key/1.0","alg":"ed25519","seed":"<64 lowercase hex>","public_key":"<64 lowercase hex>"}
```

A file that does not parse, or whose `public_key` does not match its `seed`, is never overwritten: signing fails, and the record is written unsigned with a warning.

**The signature object** is the same on every signed record:

```json
{"alg":"ed25519","public_key":"<64 lowercase hex>","sig":"<128 lowercase hex>"}
```

`sig` is the 64-byte Ed25519 signature over the record's compact JSON with the `signature` key left out and no trailing newline. `signature` is always the record's last key. A checker verifies with strict Ed25519 verification against the `public_key` in the object, so it never needs the key file.

- A stored root's signed bytes are the line's keys in the order of [Stored roots](#stored-roots), without `signature`. `doctor` re-serializes the parsed line to get them. A removal record is signed the same way, with the keys of [Removal records](#removal-records).
- A forget receipt's signed bytes are the receipt with its last key removed: cut the bytes at the last `,"signature":` and close the object with `}`. A JSON string cannot hold an unescaped `"`, so that sequence can only be the top-level key. `signing::check_object` in `dreamd-core` does this.
- Ledger edge lines are not signed. The signed root covers them.

**Key ids.** `doctor` names a key by the first 16 hex characters of the SHA-256 of its 32 raw public key bytes.

**Rotation.** There is no rotate command. To rotate, move `provenance_key.json` away; the next signature creates a new key. Old records keep verifying, because each carries its own public key. `doctor` lists every key id it sees, so a change of key shows. Which keys to trust is the reader's choice: `dreamd verify --key <public key>` faults every signature by another key. Where a team keeps its list of keys is not decided here.

## Proof object

A proof shows that one event id is a leaf under a stored root, and that the holder of the provenance key stored that root. `dreamd proof <EVENT_ID>` writes it, and `dreamd verify` checks it. It is one line of compact UTF-8 JSON and a `\n`, with keys in this order (hex cut short):

```json
{"schema_version":"provenance-proof/1.0","event_id":"evt_01ARZ3NDEKTSV4RRFFQ69G5FA1","leaf_index":1,"tree_size":3,"path":["e1a17228…","39da9abf…"],"stored_root":{"schema_version":"provenance-root/1.1","at":"2026-11-28T22:26:12Z","ledger_lines":5,"ledger_bytes":658,"ledger_sha256":"7b9bd1a5…","root":"d63a03c1…","removals_lines":0,"removals_bytes":0,"removals_sha256":"e3b0c442…","signature":{"alg":"ed25519","public_key":"274c3c32…","sig":"a134090d…"}}}
```

- `schema_version` MUST be exactly `provenance-proof/1.0`.
- `event_id` is the event the proof is for.
- `leaf_index` is the leaf's 0-based position among the leaves of the [Merkle root](#merkle-root) (unique, byte-sorted ids), and `tree_size` is how many leaves the tree has.
- `path` lists the sibling hashes from the leaf toward the root, 64 lowercase hex each. A level where the running node was promoted as the odd node contributes no entry.
- `stored_root` is a copy of the `roots.jsonl` line the path leads to, every key as stored, `signature` included ([Stored roots](#stored-roots)).

The proof carries no signature of its own. The copied stored root is signed, and the path binds the event id to that root's `root`, so editing the id, the path or the root breaks one check or the other.

**Which root.** `dreamd proof` uses the newest line of `roots.jsonl` whose covered ledger bytes still hash to `ledger_sha256`, whose Merkle root is `root`, and whose signature, if it has one, verifies. An unsigned root is used, and `dreamd verify` reports it. A ledger line appended after that root is not under it: an event learned since the last dream cycle or forget is provable after the next one. Leaves only grow, so an id that is not a leaf under the newest valid root is under no older one.

**The tree and RFC 9162.** Built bottom up with the odd node promoted, the tree has the shape of the RFC 9162 Merkle tree: it splits at the largest power of two below its size. `path` is RFC 9162's audit path (section 2.1.3.1), and a verifier walks it with RFC 9162 section 2.1.3.2. The hashes differ: dreamd hashes a leaf as SHA-256 of the event id and a node as SHA-256 of its two children, with no `0x00` / `0x01` prefixes, and the empty tree is SHA-256 of nothing. A leaf is the hash of a 30-byte event id and a node the hash of 64 bytes, so one cannot stand for the other without a SHA-256 collision. `crates/dreamd-core/tests/vectors/proof-vectors.json` holds roots and audit paths for 19 tree sizes. A unit test pins dreamd's code to that file, and the CI job `proof-vectors` recomputes it with `scripts/check-proof-vectors.py`, a separate implementation of the RFC 9162 definitions. The same script checks a proof file's path (not its signature) when given one.

**What a proof does not show.** That the event is still in the live log (a forgotten event's edges stay in the ledger, so it stays a leaf), its content, or that the key holder was honest: see [What it does not show](#stored-roots). A root that is not the store's current one is still a valid proof of membership at that time; `dreamd verify --store` says whether a store kept it.

## Audit bundle

An audit bundle is one folder an auditor can check on their own machine with no network: a copy of a store's provenance record and a manifest that commits to it. `dreamd audit export` writes it and `dreamd verify --bundle` checks it (DMD-144).

```
<bundle>/
  MANIFEST.json      the manifest below, written last
  README.txt         plain steps for the auditor, and what the bundle does not prove
  ledger.jsonl       a copy of provenance/ledger.jsonl
  roots.jsonl        a copy of provenance/roots.jsonl
  removals.jsonl     a copy of provenance/removals.jsonl (0 bytes when there are none)
  labels.jsonl       a copy of provenance/labels.jsonl (since 1.6.0; a bundle from 1.4.6 to 1.5 has none)
  review.jsonl       a copy of provenance/review.jsonl (since 1.6.0; 0 bytes when the review never ran)
  receipts/          only when --receipt is passed: the forget receipts, by file name
```

**What it holds.** Event ids, lesson ids, `skill_action` cluster keys (the ledger's `to` values), hashes and signatures, and each event's label evidence ([Label evidence](#label-evidence): its label, the channel, the harness name the caller claimed and the peer pid where one was seen), and the lesson review decisions (lesson ids, body hashes, labels and thresholds). Never an event's text, a lesson's body, or any file under `episodic/` or `semantic/`. A forget receipt holds no content either. `undos.jsonl` and the live memory files are not copied, so the edge checks of `doctor --provenance` that need them (orphans, missing edges) are not part of a bundle check.

**How the copy is taken.** The export reads only: it takes no writer lock, stores no new root and needs no daemon, so it runs while `dreamd watch` is live. The files only grow, so it reads them in the order `review.jsonl`, `labels.jsonl`, `removals.jsonl`, `roots.jsonl`, `ledger.jsonl`, and cuts each at its last `\n`. A stored root covers bytes of the ledger, the removals, the label lines and the review decisions, so every root read before the ledger covers bytes the copy holds. A write or a forget that lands between the reads can store a root that covers a label line or removal record appended after its file was read; the export drops such roots from the end of the copy (covered lengths only grow, so they are always the last lines) and says how many with `roots_left_out=`. Every removal record kept still has its forget's commit root, which was stored before the record. Ledger lines after the newest kept root are copied and counted in `uncovered_ledger_lines`; the next dream cycle or forget covers them in the store.

**The manifest.** `MANIFEST.json` is one line of compact UTF-8 JSON and a `\n`, with keys in this order (hex cut short):

```json
{"schema_version":"audit-bundle/1.0","created_at":"2026-11-29T15:00:00Z","dreamd_version":"1.4.5","files":[{"path":"README.txt","bytes":1754,"lines":40,"sha256":"5d1c…"},{"path":"ledger.jsonl","bytes":658,"lines":5,"sha256":"7b9b…"},{"path":"receipts/receipt.json","bytes":1203,"lines":1,"sha256":"aa31…"},{"path":"removals.jsonl","bytes":402,"lines":1,"sha256":"c0de…"},{"path":"roots.jsonl","bytes":1630,"lines":3,"sha256":"91f2…"}],"newest_root":"d63a03c1…","uncovered_ledger_lines":0,"key_ids":["02d7563d0d4d2dce"],"signature":{"alg":"ed25519","public_key":"274c3c32…","sig":"a134090d…"}}
```

- `schema_version` MUST be exactly `audit-bundle/1.0`. A manifest with any other key is not one.
- `created_at` is when the bundle was written, RFC 3339 UTC to the second, and `dreamd_version` the dreamd that wrote it.
- `files` lists every file in the bundle except `MANIFEST.json`, in byte order of `path`: its path relative to the bundle with `/` between parts, its size, its count of `\n`, and its SHA-256. `README.txt` is listed, so its instructions cannot be changed unseen.
- `newest_root` is the `root` of the last stored root in the copied `roots.jsonl`, or `null` when there is none. `uncovered_ledger_lines` is how many copied ledger lines come after the lines that root covers.
- `key_ids` names each key that signed a stored root, a removal record or a receipt in the bundle, in the order first seen ([Key ids](#signatures)).
- `signature` is the provenance key's signature over the manifest without it ([Signatures](#signatures)), re-serialized in key order. It is absent when `~/.agent/provenance_key.json` cannot be read; the export never creates a key, and prints a note.

**What `dreamd verify --bundle` checks.** In order:

1. `MANIFEST.json` exists (`no_manifest`) and parses as an `audit-bundle/1.0` manifest (`wrong_schema`). Otherwise nothing else in the bundle is checked against it.
2. Its signature: `unsigned_manifest` when there is none, `bad_signature` when it does not verify.
3. Every listed path is relative and stays inside the bundle, and none is listed twice or names the manifest (`bad_path`). Every listed file exists (`missing_file`) with the listed size and SHA-256 (`file_changed`). No other file is in the folder (`unlisted_file`).
4. The `--store` checks of [Verification](#verification) on the bundle's files: every stored root, every removal record, every label line, every signature. A bundle with no `labels.jsonl` (from 1.4.6 to 1.5) reads it as empty, and its 1.1 roots cover none.
5. Each listed receipt under `receipts/`: the receipt checks of [Verification](#verification), against the bundle's removal records.

`--key` pins the keys as everywhere else: the manifest's signature is checked against them too.

**What a bundle does not show.**

- That a removed memory is gone from every copy. A removal record shows that a forget ran and what root it left; the receipt lists the places it could not clear ([`dreamd forget`](#dreamd-forget-event_id)).
- That the key holder was honest. The owner can rewrite the store, export again and sign it ([What it does not show](#stored-roots)). A bundle or receipt someone else kept from earlier is the outside check: its stored roots must still be lines of a later bundle's `roots.jsonl`.
- That it is the newest record. It is the record as of `created_at`.

## Verification

`dreamd verify` carries out these checks. Each signature is checked with strict Ed25519 against the `public_key` in it ([Signatures](#signatures)), so the verifier needs no key file.

A proof:

1. `schema_version` is `provenance-proof/1.0`, `stored_root` is a `provenance-root` line this version reads, and `event_id` is an event id. Otherwise `wrong_schema` or `bad_event_id`.
2. Set `h = SHA-256(UTF-8 bytes of event_id)`, and walk `path` with RFC 9162 section 2.1.3.2 from `leaf_index` in a tree of `tree_size`, with SHA-256(left || right) for each step. A path of the wrong length for that position, or a hash that is not 64 lowercase hex, is `bad_path`.
3. Compare the result with `stored_root.root`: `root_mismatch` on a difference.
4. Verify `stored_root.signature` over the stored root line without it, re-serialized in key order: `unsigned_root` when there is none, `bad_signature` when it does not verify.

A forget receipt: its signature, as `signing::check_object` does ([Signatures](#signatures)). `unsigned` when it has none (a `forget-receipt/1.0` or `1.1`, or a receipt written without the key), `bad_signature` when it does not verify.

A bundle (`--bundle`): the checks of [Audit bundle](#audit-bundle), then the store and receipt checks below on its copies.

A store (`--store`): the stored-root and removal-record checks of `dreamd doctor --provenance` ([Stored roots](#stored-roots), [Removal records](#removal-records)) the label line checks ([Label evidence](#label-evidence)) and the review decisions ([Lesson review](#lesson-review): `corrupt_review review_line=<n>`), on the copied files. Its `verify: store=` line ends with `labels=<n> review=<n>`. The edge checks against the live memory files (orphans, missing edges) need the project and are `doctor`'s alone. With a store, a proof's `stored_root` must equal a line of its `roots.jsonl` (`root_not_in_store`), and a receipt's SHA-256 must be the `receipt_sha256` of a removal record for the same event (`no_removal_record`, `record_event_mismatch`).

With `--key`, every signature checked (proofs, receipts, stored roots, removal records) must be by one of the given public keys: `untrusted_key` otherwise.

## Commands

These commands use the ledger. `doctor --provenance`, `doctor --trust`, `forget`, `proof` and `audit export` run from inside a project with an `.agent/` store; `verify` runs anywhere.

### `dreamd doctor --provenance`

Runs the usual `dreamd doctor` checks and adds the ledger check. It reads the ledger, the stored roots and the live memory files and writes nothing. On a clean ledger (a missing ledger is clean, with the empty-ledger root) it prints the root and the last stored root:

```text
provenance: ok root=947fd36f0f499ed5c8264760bed5f7dc24ee2dd216c5334946e5981897e04969
provenance: stored_roots=3 last_root=947fd36f0f499ed5c8264760bed5f7dc24ee2dd216c5334946e5981897e04969 last_at=2026-11-28T16:50:00Z covers_lines=5
provenance: signed_roots=3 unsigned_roots=0 keys=5f0c2a9d41e7b3c8
```

With no stored root yet, the second line is `provenance: stored_roots=0  (no dream cycle or forget has stored a root yet)`.

After a `dreamd forget`, the forgotten event's old edges are printed as `forgotten`, each with the removal record that explains it, and are not faults:

```text
provenance: ok root=947fd36f0f499ed5c8264760bed5f7dc24ee2dd216c5334946e5981897e04969
provenance: forgotten line=2 kind=index_doc from=evt_01M3YEGYTBD28RKHZKAEDN1BVD to=evt_01M3YEGYTBD28RKHZKAEDN1BVD removals_line=1
provenance: forgotten_edges=1
provenance: stored_roots=5 last_root=947fd36f0f499ed5c8264760bed5f7dc24ee2dd216c5334946e5981897e04969 last_at=2026-11-28T17:02:11Z covers_lines=5
provenance: signed_roots=5 unsigned_roots=0 keys=5f0c2a9d41e7b3c8
provenance: removal removals_line=1 at=2026-11-28T17:02:11Z event=evt_01M3YEGYTBD28RKHZKAEDN1BVD key=5f0c2a9d41e7b3c8
provenance: removals=1
```

Otherwise it prints the root, one line per fault, and a count, and `doctor` exits 1:

```text
provenance: root=947fd36f0f499ed5c8264760bed5f7dc24ee2dd216c5334946e5981897e04969
provenance: orphan line=2 kind=index_doc from=evt_01M3YEGYTBD28RKHZKAEDN1BVD to=evt_01M3YEGYTBD28RKHZKAEDN1BVD
provenance: 1 fault(s)  [WARNING: ledger disagrees with the live memory files]
provenance: stored_roots=3 last_root=947fd36f0f499ed5c8264760bed5f7dc24ee2dd216c5334946e5981897e04969 last_at=2026-11-28T16:50:00Z covers_lines=5
```

A ledger edited after a stored root:

```text
provenance: root=947fd36f0f499ed5c8264760bed5f7dc24ee2dd216c5334946e5981897e04969
provenance: stored_root_mismatch roots_line=1 reason=bytes_changed at=2026-11-28T16:50:00Z ledger_lines=5 root=947fd36f0f499ed5c8264760bed5f7dc24ee2dd216c5334946e5981897e04969
provenance: 1 fault(s)  [WARNING: the ledger changed after a stored root; it may have been edited]
provenance: stored_roots=1
```

| Line | Meaning |
|---|---|
| `provenance: orphan line=<n> kind=… from=… to=…` | Ledger line `<n>` is a well-formed edge whose `from` event is not in the live episodic log, and no removal record explains it. |
| `provenance: forgotten line=<n> kind=… from=… to=… removals_line=<m>` | Ledger line `<n>` is an edge of an event that `dreamd forget` removed: its `from` is not in the live log, and line `<m>` of `removals.jsonl` is a removal record for that id that doctor does not flag. Printed after the faults. Not a fault. |
| `provenance: forgotten_edges=<count>` | How many `forgotten` lines were printed. Printed when there is at least one. Not a fault. |
| `provenance: missing line=0 kind=… from=… to=…` | The current `LESSONS.md` (its `citations`, or its cluster in `recurrence_counts.json`) implies a `lesson_citation` or `recurrence` edge that the ledger does not have. |
| `provenance: corrupt line=<n>` | Ledger line `<n>` is not a valid edge (see Merkle root above). |
| `provenance: stored_root_mismatch roots_line=<n> reason=… at=… ledger_lines=… root=…` | Line `<n>` of `roots.jsonl` no longer matches the ledger; see [Stored roots](#stored-roots) for each `reason`. |
| `provenance: corrupt_stored_root roots_line=<n>` | Line `<n>` of `roots.jsonl` is not a stored root. |
| `provenance: bad_signature roots_line=<n> at=… key=<key id>` | Line `<n>` of `roots.jsonl` is signed, and the signature does not verify. |
| `provenance: unsigned_after_signed roots_line=<n> at=…` | Line `<n>` of `roots.jsonl` has no signature and comes after a signed line. |
| `provenance: bad_signature removals_line=<n>`, `unsigned_after_signed removals_line=<n>`, `removal_root_mismatch removals_line=<n>`, `corrupt_removal removals_line=<n>` | Line `<n>` of `removals.jsonl` is flagged; see [Removal records](#removal-records). |
| `provenance: removal removals_line=<n> at=… event=<id> key=<key id or unsigned>` | One removal record. Printed for every record, oldest first. Not a fault. |
| `provenance: removals=<count>` | How many removal records there are. Printed when there is at least one. Not a fault. |
| `provenance: signed_roots=<n> unsigned_roots=<n> keys=<ids>` | How many stored roots carry a signature, how many do not, and the id of each key that signed one (`none` if no line is signed). Printed when any root is stored. Not a fault. |
| `provenance: stored_roots=<count> …` | How many roots are stored and, when none mismatches, the last one. Not a fault. |
| `provenance: skipped_unknown_kind=<count>` | Lines with an unknown `kind` were skipped. Printed only when the count is above 0. Not a fault. |

An event with no `index_doc` edge is not reported: the index may not have committed it yet.

Orphans are expected, and permanent, after anything that removes an event from the live log while its edges stay in the append-only ledger: the dream cycle's decay pruner, or `dreamd memory checkout` of an older snapshot. No command clears them. A `dreamd forget` leaves the same edges, but it also leaves a removal record, so they are printed as `forgotten` and the check passes. A record that doctor flags (`bad_signature`, `unsigned_after_signed`, `removal_root_mismatch`) explains nothing, and a deleted record is caught by the stored roots; in both cases the edges are orphans again. `dreamd doctor --repair` rebuilds the Tantivy index and does not touch the ledger.

### `dreamd doctor --trust`

**Since 1.6.0 (DMD-252).** Runs the usual `dreamd doctor` checks and adds the trust label check. It reads the log, the ledger, the stored roots, `labels.jsonl`, `review.jsonl` and `LESSONS.md`, and writes nothing. On a clean store:

```text
trust: ok labels_lines=12 live_events=12
trust: covered_lines=12 uncovered_lines=0 lines_for_gone_events=0
trust: counter_rollback=0 harness_mismatch=0 registered_clients=0
trust: labels unknown=0 legacy=9 local_unverified=3 registered_client=0 daemon=0
trust: channels migration=9 unix_socket=3
trust: single_observer_lessons=1
trust: single_observer lesson=lsn_evt_01M3YEGYTBD28RKHZKAEDN1BVD observer=local sources=3
trust: review=on review_min=legacy held=1 released=0 rejected=0 withdrawn=0
trust: review last_cycle promoted=2 held=1 at=2026-12-08T13:00:00Z
trust: held lesson=lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FA0 label=unknown review_min=legacy since=2026-12-08T13:00:00Z
```

Otherwise it prints one line per fault and a count, and `doctor` exits 1:

```text
trust: unlabelled_event event=evt_01ARZ3NDEKTSV4RRFFQ69G5FA9
trust: 1 fault(s)  [WARNING: live events have no label line and read unknown; if this store was written before labels, run `dreamd labels migrate --dry-run`]
```

| Line | Meaning |
|---|---|
| `trust: labels_shorter roots_line=<n> …`, `trust: labels_changed roots_line=<n> …` | A covered label line was deleted or edited after line `<n>` of `roots.jsonl` was stored. Fault. |
| `trust: corrupt_label labels_line=<n>` | Line `<n>` of `labels.jsonl` is not a label line, or its rank is not its label's. Fault. |
| `trust: unlabelled_event event=<id>` | A live event has no label line, so it reads `unknown`. The first 20 are listed, then a count. A store written before labels has these until `dreamd labels migrate` (or the next dreamd that opens it under the writer lock) gives them `legacy`. Fault. |
| `trust: edge_cycle lesson=<id>` | The lesson is on a cycle of lesson inputs (the latest cycle's `lesson_input` edges and its `LESSONS.md` citations). The ledger refuses such an edge, so this means a hand edit. Every lesson on it reads `unknown`. Fault. |
| `trust: covered_lines=<n> uncovered_lines=<n> lines_for_gone_events=<n>` | Label lines under the newest stored root, lines after it (the next cycle or forget covers them), and lines of events no longer in the live log, which are kept on purpose. Not a fault. |
| `trust: counter_rollback client=<id> labels_line=<n>` | Line `<n>` records an accepted counter for that client at or below an earlier accepted one. The writer accepts only rising counters, so this means a hand edit. Fault. |
| `trust: counter_rollback=<n> harness_mismatch=<n> registered_clients=<n>` | Registered client checks ([Registered clients](#registered-clients)): rollbacks (each a fault, listed above), label lines whose registered name differs from the claimed harness (not a fault), and active clients. |
| `trust: labels …`, `trust: channels …` | Live events per label (every label listed, an event with no line as `unknown`) and per channel of the line that set its label (`none` for no line). Not a fault. |
| `trust: review_shorter roots_line=<n> …`, `trust: review_changed roots_line=<n> …`, `trust: corrupt_review review_line=<n>` | A covered review decision was deleted or edited, or a line of `review.jsonl` does not parse ([Lesson review](#lesson-review), DMD-129, since 1.6.0). Fault. |
| `trust: review=<on\|off> review_min=<label> held=<n> released=<n> rejected=<n> withdrawn=<n>`, `trust: review last_cycle promoted=<n> held=<n> at=…` (or `last_cycle=none`), `trust: held lesson=<id> label=<l> review_min=<l> since=…` | The opt-in lesson review: whether it is on and its threshold, the lessons held now (the first 20 listed), decisions so far, and what the last cycle with candidates promoted and held. Report only, never a fault. |
| `trust: unsigned_release review_line=<n>` | A `released` line with no signature, or one that does not verify, so it endorses nothing ([Lesson review](#lesson-review), DMD-129, since 1.6.0). Fault. |
| `trust: single_observer_lessons=<n>`, `trust: single_observer lesson=<id> observer=<o> sources=<n>` | Lessons in `LESSONS.md` with at least one live source whose live sources all come from one observer ([Shared memory](#shared-memory-observers-depth-and-relayed), DMD-254, since 1.6.0): where one agent repeating itself can look like broad support. The first 20 are listed, then a count. Report only, never a fault. |

What a clean check shows and does not show is in [Label evidence](#label-evidence): the key holder stored these labels and nobody changed them, not that the key holder was honest. A label says which channel a memory came through, never that it is true. `doctor --trust` refuses nothing and changes no label.

### `dreamd forget <EVENT_ID>`

Removes one event from the live episodic log, pinned or not, the lesson state built from it or naming it, and the copies of it that dreamd keeps under `.agent/`. It does not rewrite git history: it reports the commits that still hold the event and prints a command you can run (see [Git history](#git-history)).

```text
$ dreamd forget --dry-run evt_01M3YEGYSZVX7594HBPM64XHR6
would_remove=true lesson=unlinked
would_clear: live_log lessons recurrence_sidecar branch_objects index
would_touch: .agent/episodic/AGENT_LEARNINGS.jsonl
would_touch: .agent/semantic/LESSONS.md
would_touch: .agent/semantic/recurrence_counts.json
would_touch: .agent/.dreamd/branches/objects/3f5c…a91e
would_touch: .agent/.dreamd/branches/refs/snap-20261126t081300z
would_touch: .agent/.dreamd/index/
remaining: git_history commits=2 first=a7cde9d… last=461bf14… paths=.agent/episodic/AGENT_LEARNINGS.jsonl
$ dreamd forget --proof receipt.json evt_01M3YEGYSZVX7594HBPM64XHR6
removed=true lesson=unlinked proof=receipt.json
cleared: live_log lessons recurrence_sidecar branch_objects index
remaining: git_history commits=2 first=a7cde9d… last=461bf14… paths=.agent/episodic/AGENT_LEARNINGS.jsonl
verified: complete_in_store files=41 index_documents=212 text=checked
not_checked: git_history_contents git_unreachable_objects git_remotes_and_clones mcp_client_transcripts llm_providers daemon_home debug_stderr backups_and_sync freed_disk_blocks
```

These lines go to stdout (commit ids are shortened here; the command prints them in full). The note about git history goes to stderr.

- Line 1 is the result. `removed` is `true` when the id was in the live log. `lesson` is described below.
- `cleared:` lists the places the command removed the event from, in the order of the table below. There is no `cleared:` line when it found the event nowhere it can clear; then it writes nothing, not even the receipt.
- Each `remaining:` line names one place where a copy is still kept.
- `verified:`, `still_present:` and `not_checked:` report the rescan; see [Rescan](#rescan).

| `cleared` | What the command did there |
|---|---|
| `live_log` | Removed the event's line from `episodic/AGENT_LEARNINGS.jsonl`. Every other line keeps its bytes. |
| `lessons` | Rewrote or deleted `semantic/LESSONS.md`; see `lesson` below. |
| `recurrence_sidecar` | Recounted `semantic/recurrence_counts.json` without the event. The file holds counts per cluster, never ids or content. |
| `decay_archive` | Removed the event's line from each `.agent/.dreamd/snapshots/<YYYY-MM-DD>.jsonl` that held it, where the decay pruner archives events. A day file left empty is deleted. |
| `migrate_backup` | Removed the event's line from `episodic/AGENT_LEARNINGS.jsonl.bak`, which `dreamd migrate` writes. A backup left empty is deleted. |
| `branch_objects` | Every autosnap and memory branch object under `.agent/.dreamd/branches/objects/` that held the event was rewritten without it, its refs were moved to the new object, and the old object was deleted. Objects that held the event and that no ref named were deleted once more than an hour old, the grace period object collection uses: `dreamd memory branch` names its object only after writing it. See [`branching.md`](./branching.md). |
| `index` | Deleted the event's document from `.agent/.dreamd/index/` and re-indexed the lesson layer, then merged every segment holding a deleted document and deleted the files the merge replaced. A Tantivy delete only marks a document deleted; until a merge, its stored text stays in the segment files. |

The changes to the live files, the decay archive, the migrate backup, the refs and `HEAD` commit through one redo WAL, the same one a dream cycle uses: after a crash the next writer rolls it forward, so those files are either as they were or fully forgotten. New branch objects are written before that commit, as a dream cycle writes its autosnap object, and nothing names them until it lands; the old objects are deleted after it, and a crash in between leaves an unnamed old object that the next forget of the id, or the next dream cycle, deletes once it is an hour old. The index pass runs after the commit, and the git history check only reads.

`lesson` is one of:

| `lesson=` | What happened to `semantic/LESSONS.md` |
|---|---|
| `untouched` | There is no lesson file, or it does not name the id and is not a model-written lesson over the id's cluster. |
| `citation_dropped` | The lesson is deterministic (`prompt_version` `deterministic-only`), and the id was in `citations` but was not its exemplar. Only a hand-edited file has that shape. The id was removed from `citations`, and the file was rewritten. |
| `unlinked` | The id was the lesson's exemplar. Or the lesson was written by a model, and the event was in its cluster (its `skill_action` is the lesson's `cluster_key` or under it) or among its citations: the model saw every event of the cluster, so its prose can hold any of them. The file was deleted, and no replacement lesson is selected until the next dream cycle. |

The same rule decides what happens to the `LESSONS.md` inside each branch object. Pins on the lesson's other citations stay; `dreamd archive --force-unpin <id>` removes one. The command does not run a dream cycle and does not decay other events.

| `remaining` | Meaning |
|---|---|
| `git_history` | Commits in the project's git repository that hold the event. See [Git history](#git-history). `unchecked` instead of a count means the repository could not be read. |
| `git_commit_message` | Commits reachable from `HEAD` or any ref whose message names the event's id, such as a dream cycle commit's `cited:` and `pinned:` lines. `commits`, `first` and `last`. Counted whether or not the commit's files also hold the event. See [Git history](#git-history). |
| `git_reflog` | Commits that only a reflog entry reaches, not `HEAD`, a branch, a tag or the stash, whose files or message hold the event: left by a reset, a rebase, an amend or a dropped stash entry. `commits` and `paths`. See [Git history](#git-history). |
| `branch_object` | An object the command could not clear. `reason` is `failed_hash_check` (the object was edited or is corrupt), `unfinished_write` (a `.partial` directory left by a crash), or `not_cleared` (no ref names it and it is less than an hour old, or it could not be rewritten or deleted, or it holds the id only in a file the command does not rewrite). `refs` and `head` say what names it. |
| `decay_archive`, `migrate_backup` | The file still holds the event after the commit. |
| `index` | `refresh_failed`: the delete or the re-index failed, and recall may still return the event. `merge_pending`: the merge failed or left a segment holding deleted documents. `files_not_removed`: the merge worked, but some replaced files could not be deleted. `dreamd doctor --repair` deletes the index and rebuilds it from the log. |
| `daemon_log` | A daemon log file with lines that hold the event's id: `~/.agent/dreamd.log` (or `<socket>.log` for a daemon on another `DREAMD_SOCK`), or its rotated `.1`. `file` and `lines`, or `unchecked` when the file could not be read. The file is named with `~/` when it is under your home. Every project the daemon serves writes to this log, so the command reads it and never edits it. See [The daemon log](#the-daemon-log). |

#### Rescan

After the index pass, the command checks its own work instead of trusting its plan. It reads every regular file under `.agent/` (symlinks are not followed) except `.agent/.dreamd/writer.lock`, which the forget holds and which names only the holder's pid and kind, and every stored document of every index segment, deleted documents included, because segment files are compressed and their bytes alone do not show what they hold. It looks for two things: the event id, and the event's text (its `content`, read before the forget, held in memory only, and matched both raw and JSON-escaped). Text shorter than 16 bytes is not matched, because a short phrase matches unrelated files; then only the id is checked and `text=too_short` says so. Part of the text is matched too: every 16-byte run of the text, raw or JSON-escaped, that holds at least 8 letters or digits and that no other record in the store holds (in the live log, the decay archive, the migrate backup or a branch object). A file that holds such a run but not the whole text is reported with `match=text_fragment`. Runs another record holds are left out, so wording the events of a cluster share does not count; a common phrase that a working file happens to repeat can still be reported, so check the file the line names. `text=not_captured` means no copy of the record was found to read the text from.

`verified: complete_in_store` means the rescan read all of that and found neither the id nor the text nor a fragment of it, apart from the provenance files (the ledger keeps the id in its old edges, and a removal record names it), which keep the id by design so the forget stays traceable (the receipt lists those files under `kept_by_design`; the ledger's text is still checked). `verified: partial` means at least one file still holds one of them, or could not be read. Then there is one line per file:

```text
still_present: agent_files .agent/working/WORKSPACE.md match=text
```

| `still_present` area | Where |
|---|---|
| `live_log`, `lessons`, `recurrence_sidecar`, `decay_archive`, `migrate_backup` | The files of the first table above. |
| `branch_objects` | `.agent/.dreamd/branches/`, any object, named or not. |
| `index` | `.agent/.dreamd/index/`. `match=index_document` is a segment's stored document, live or deleted; `match=unreferenced_segment_file` is a segment file no searchable segment uses, which the rescan cannot read and so does not count as clear. |
| `stage_and_wal` | `.agent/.dreamd/stage/` or the redo WAL, left by a crash. |
| `ledger` | The provenance ledger holding the text, which it never should. |
| `agent_files` | `working/`, `personal/`, `skills/`, `protocols/`: files a person or an agent wrote. The command never edits them. Remove the text yourself. |
| `other` | Any other file under `.agent/`, such as `.agent/.dreamd/agent.log`. |

`match` is `id`, `text`, `text_fragment`, `index_document`, `unreferenced_segment_file` or `unreadable`. A line can hold the text without the id: another event whose content repeats it is reported with `match=text`, though `forget` removes only the one event.

`not_checked:` names, every time, what the rescan does not read: the contents of git history (counted separately, with commit messages, see [Git history](#git-history)), unreachable git objects that no reflog names (commits a reflog reaches are counted, see [Git history](#git-history)), remotes and clones, MCP client transcripts, model providers that received the text, the daemon home `~/.agent/` (the daemon log is read for the id, see `daemon_log` above), the stderr of `dreamd mcp` at debug or trace level, backups and sync, and freed disk blocks. `complete_in_store` is a statement about `.agent/` only.

The rescan finds exact text, whole or in 16-byte runs. It does not find a run that another record also holds, so part of the text copied into another memory is not found (a copy of the whole text is). It does not find a paraphrase, such as a model or an agent rewording the memory into another file. It does not stop the event from coming back: a `git checkout`, revert or merge of an older commit can restore the line, and nothing records that the id was forgotten.

- `--dry-run` prints `would_remove=`, `would_clear:` and one `would_touch:` line per file, object or ref it would change, plus the `remaining:` lines and, on stderr, the git note and `dreamd: dry run; nothing written`. It does not rescan. It writes nothing and does not check for a running daemon. It cannot be combined with `--proof`. `would_touch:` lists memory files, copies, objects and refs; every forget also updates `state.json`, and may append ledger edges for a lesson that stays.
- `--proof <PATH>` writes a forget receipt to `PATH` after a forget that cleared anything.
- With or without `--proof`, a forget that cleared anything appends a signed removal record to `provenance/removals.jsonl` and stores a root over it ([Removal records](#removal-records)). A dry run, and a forget that found the id nowhere, write no record.
- Stop `dreamd watch` first. With a live daemon the command refuses: `dreamd: error — daemon is running; stop it first`.

| Exit | When |
|---|---|
| 0 | Something was cleared and the rescan says `complete_in_store`, the id was found nowhere (`removed=false` and no `cleared:` line), or a dry run. Git history listed as `remaining` does not change the exit code. |
| 1 | Daemon running, a dream cycle is marked in progress, or an I/O, index refresh, receipt-write or removal-record failure. An index or receipt failure is reported after the result lines; the removal itself is not rolled back. |
| 2 | The argument is not an event id (`evt_` + 26 Crockford base32 characters), no `.agent/` store was found, or a usage error. |
| 3 | The forget committed, and the rescan says `partial`: a file under `.agent/` still holds the id or the text, or could not be read. The `still_present:` lines name them. Exit 1 takes precedence. |

`dreamd forget` is not supported on Windows, where the atomic file replace it depends on is unavailable.

#### Git history

`dreamd forget` never rewrites git history. When the project is in a git repository, it reads every commit reachable from `HEAD` and from every ref (branches, tags, remote-tracking branches, the stash) and counts the ones whose `.agent/episodic/AGENT_LEARNINGS.jsonl` or `.agent/semantic/LESSONS.md` holds the event id. A dream cycle commits both files after each cycle, so an event that lived through one cycle is usually in at least one commit. The count, the first and last of those commits (by ancestry), and the paths go to stdout and the receipt.

It then reads the reflog of `HEAD` and of every ref, older stash entries included, and counts the commits that only those entries reach and whose files or message hold the event: a commit left by `git reset`, a rebase or `git commit --amend`, or a dropped stash entry. Git keeps them, blobs and all, until the reflog entry expires (90 days by default, 30 for an entry no ref reaches) and `git gc` prunes them. They go to stdout as `remaining: git_reflog commits=N paths=…` and to the receipt as a `git_reflog` entry, apart from `git_history`, because no branch would show them.

Unreachable objects that no reflog names are not looked for: finding them means reading every object in the repository, which is slow on a large one. A deleted branch's reflog is deleted with it, so its commits are such objects until `git gc` prunes them. The receipt lists `git_unreachable_objects` under `not_checked` every time. Other files in those commits are not read for the id.

It also reads the message of every commit it walks (DMD-108). A dream cycle commit message names the ids the cycle's lessons cited and pinned (`cited: <ids>` and `pinned: <ids>`), so a commit can name the id when its files no longer do, for example after a rewrite that changed blobs only. The reachable commits whose message holds the id go to stdout as `remaining: git_commit_message commits=N first=… last=…` and to the receipt as a `git_commit_message` entry, counted apart from `git_history`. A reflog-only commit whose message holds the id is counted under `git_reflog`. Messages hold ids, never content.

On stderr it prints a command you can run yourself:

```sh
git filter-repo --blob-callback 'd = blob.data; s = b"---\nlast_updated:"; blob.data = (b"".join(s + x for x in d.split(s)[1:] if b"evt_01M3YEGYSZVX7594HBPM64XHR6" not in x) if d.startswith(s) and b"<!-- dreamd:lesson id=\"" in d else b"".join(l for l in d.splitlines(True) if b"\"id\":\"evt_01M3YEGYSZVX7594HBPM64XHR6\"" not in l)) if b"evt_01M3YEGYSZVX7594HBPM64XHR6" in d else d' --message-callback 'm = message.splitlines(True); m = [b" ".join(w for w in l.rstrip(b"\r\n").split(b" ") if w != b"evt_01M3YEGYSZVX7594HBPM64XHR6") + l[len(l.rstrip(b"\r\n")):] if l.startswith((b"cited: ", b"pinned: ")) else l for l in m]; m = b"".join(l for l in m if l.strip() not in (b"cited:", b"pinned:")); return m.rstrip(b"\n") + message[len(message.rstrip(b"\n")):] if b"evt_01M3YEGYSZVX7594HBPM64XHR6" in message else message'
```

In every file of every commit that holds the id, it empties a `LESSONS.md` (as `forget` deletes a lesson built from the event) and drops the line holding the record's `"id":"<id>"` from any other file, which in dreamd's files is the event's own log line. In every commit message, it takes the id off the `cited:` and `pinned:` lines and keeps the other ids, and drops such a line once no id is left on it. A message line you wrote yourself that names the id is left as it is, so after the rewrite `git_commit_message` can still count that commit.

What it changes beyond the event, found by running it on a test repository with git-filter-repo 2.47.0 (DMD-79):

- It does not look at paths. A file anywhere in the repository that starts with `---` and `last_updated:` and holds the id is emptied whole, and a line holding `"id":"<id>"` is dropped from any file, not only under `.agent/`. Files that mention the id another way are left as they were.
- An emptied `LESSONS.md` loses every lesson it held, not only the one built from the event. Only past commits change: the live `LESSONS.md`, which `forget` already rewrote, no longer holds the id.
- It drops commits the rewrite leaves empty.
- It removes the `origin` remote, so add it back before you push.

In that run every other event kept its log line in every commit, no reachable blob and no object in the rewritten clone held the event's text, the dream cycle commit message lost the id from its `cited:` and `pinned:` lines and kept the other ids, and `dreamd forget --dry-run` in the clone reported no `git_history` or `git_reflog`. Before you run it:

- It needs [git-filter-repo](https://github.com/newren/git-filter-repo), a separate install.
- It rewrites the id of every commit on every branch, and ends with `git reset --hard`: commit or stash your work first.
- It refuses a repository that is not a fresh clone unless you add `--force`.
- It ends by expiring every reflog and pruning old objects, so it also removes the commits counted under `git_reflog`. Reflog entries you wanted to keep go with them.

When only reflog entries reach the event (`git_reflog`, and no `git_history` or `git_commit_message`), there is no commit to rewrite, and the command printed instead is:

```sh
git reflog expire --expire=now --all && git gc --prune=now
```

It drops every reflog entry of every ref, older stash entries included, and deletes every object nothing else names. It cannot be undone. dreamd never runs it.

- Clones, forks and remotes keep their copies until each of them rewrites too, and pushing the rewrite needs `--force`. A hosting service can keep copies longer (pull request refs, caches).

The receipt never states that the event is gone from git. `remaining` lists the commits as they were when the command ran.

#### The daemon log

`dreamd watch` writes its log to `~/.agent/dreamd.log` (or `<socket>.log` for a daemon on another `DREAMD_SOCK`) and renames it to `dreamd.log.1` at a start once it reaches 8 MiB. Warning lines can hold an event id: a dream cycle that skips a lesson whose exemplar is missing logs the exemplar's id. The command reads that log and its `.1`, the ones the daemon on the same `DREAMD_SOCK` writes, and counts the lines that hold the id (DMD-110). They go to stdout as `remaining: daemon_log ~/.agent/dreamd.log lines=N`, and to the receipt as a `daemon_log` entry. On stderr:

```text
dreamd: the daemon log still holds evt_… in ~/.agent/dreamd.log. dreamd does not edit the log: every project the daemon serves writes to it.
dreamd: to remove it, stop the daemon, then delete those lines or the file. The daemon starts a new log when it next runs.
```

It matches the id only. At `DREAMD_LOG=debug` or `trace` the daemon log can also hold the event's text, which the command does not look for. It does not read the logs of a daemon on another socket.

**The forget receipt.** One line of compact JSON with a trailing newline. The `forget-receipt/1.0` keys come first, in their 1.0 order and meaning, then the 1.1 keys `cleared`, `remaining` and `verification`, then the 1.2 key `signature` (shown here with the hex cut short):

```json
{"schema_version":"forget-receipt/1.2","event_id":"evt_01M3YEGYTBD28RKHZKAEDN1BVD","removed":true,"lesson":"untouched","root":"947fd36f0f499ed5c8264760bed5f7dc24ee2dd216c5334946e5981897e04969","orphans":[{"line":2,"kind":"index_doc","from":"evt_01M3YEGYTBD28RKHZKAEDN1BVD","to":"evt_01M3YEGYTBD28RKHZKAEDN1BVD"}],"cleared":["live_log","recurrence_sidecar","branch_objects","index"],"remaining":[{"place":"git_history","commits":2,"first":"a7cde9dc6e15a637a3264dc9abf0964b6aa4a6a2","last":"461bf14c8ec229de9cc9e429784eab056f0fb9a0","paths":[".agent/episodic/AGENT_LEARNINGS.jsonl"]}],"verification":{"status":"complete_in_store","files_read":41,"index_documents_read":212,"text":"checked","still_present":[],"kept_by_design":[{"area":"ledger","path":".agent/.dreamd/provenance/ledger.jsonl","match":"id"}],"not_checked":["git_history_contents","git_unreachable_objects","git_remotes_and_clones","mcp_client_transcripts","llm_providers","daemon_home","debug_stderr","backups_and_sync","freed_disk_blocks"]},"signature":{"alg":"ed25519","public_key":"3d4017c3…","sig":"92a009a9…"}}
```

`root` is the Merkle root recomputed from the ledger after the removal. `orphans` lists the ledger lines whose `from` is the forgotten id. `removed` is `true` when the id was in the live log or in the decay archive and the forget removed it from there. Since 1.7.0 exact recall reads the decay archive (DMD-10), so an archived event is a memory recall can return and clearing it is a removal; before 1.7.0 such a forget printed `removed=false`. `removed` is `false` only when the id was in neither and only other copies of it (the migrate backup, a branch object) were cleared. `cleared` holds the tokens of the first table above. Each `remaining` entry is an object with a `place` key and the fields of the second table: `git_history` has `commits`, `first`, `last` and `paths` (or `unchecked`); `git_commit_message` has `commits`, `first` and `last`; `git_reflog` has `commits` and `paths`; `branch_object` has `object`, `refs`, `head` and `reason`; `decay_archive` and `migrate_backup` have `file`; `index` has `reason`; `daemon_log` has `file` and `lines` (or `unchecked`). `verification` is the [Rescan](#rescan): `status`, `files_read`, `index_documents_read` (`null` without an index), `text`, `still_present` and `kept_by_design` (objects with `area`, `path` and `match`), and `not_checked`. The receipt holds ids, commit ids, paths relative to the project, daemon log file names and counts. It never holds the memory's content. It is a record of what the command did and found. `signature` is the provenance key's signature over the receipt without that key ([Signatures](#signatures)), so an edit to any byte of the receipt makes it fail `signing::check_object`, and `dreamd verify` reports it; if the key could not be read or created, the receipt is written without `signature` and a warning is logged. The receipt is not the Proof object above: it does not prove membership under a root by itself. Because ledger lines are never removed, the forgotten id is still a leaf under `root`; the receipt shows the id's edges are now orphans, not that the id left the ledger.

**What `dreamd forget` does not remove.**

- Git history, until you rewrite it, and every clone, fork and remote until each one rewrites too.
- The messages of dream cycle commits, which list cited and pinned ids (`cited:`, `pinned:`), until you rewrite history. They are counted under `remaining` as `git_commit_message`, and the printed command takes the id off those lines. They hold ids, not content.
- The ledger keeps the event id in its old edge lines, and the removal record names it (ids only, never content). This is a stated boundary; see [The forgotten id stays in the ledger](#the-forgotten-id-stays-in-the-ledger).
- Anything listed under `remaining` or `still_present`. Files under `working/`, `personal/`, `skills/` and `protocols/` are reported, never edited.
- The logs. The daemon log is reported under `remaining` and never edited ([The daemon log](#the-daemon-log)). With `DREAMD_LOG=debug` or `trace`, `dreamd mcp` logs each request in full, content included, to its stderr, which your harness may keep ([SECURITY.md](../SECURITY.md)). That stderr is not dreamd's file, and the command does not read it.
- Another event whose own content repeats the text. `forget` removes one event, by id.
- Copies outside dreamd's files: another checkout of the project, backups, and any text already read out of dreamd, such as an agent's context or transcript, or another tool's memory.
- A branch object's recurrence sidecar keeps counts that include the event (counts only).

#### The forgotten id stays in the ledger

`dreamd forget` does not take the event id out of `ledger.jsonl` (DMD-114). This is a boundary of what forget removes, chosen on purpose:

- **The ledger holds ids, never content.** An edge line is `kind`, `from` and `to`: event ids, lesson ids and `skill_action` cluster keys. The rescan still checks the ledger for the event's text, and reports it if it is there.
- **The id is the record that the event existed and was removed.** Together with the removal record, it is what lets an owner or an auditor see that a forget ran on that id. Removing it would erase the trace the forget is meant to leave.
- **The file stays append-only, and roots stay stable.** A writer MUST NOT rewrite the ledger, and every stored root, signed root, membership proof and forget receipt commits to the leaves, orphans included ([Merkle root](#merkle-root)). Taking the id out would change the root under every one of them.

So after a forget: the id's old edges stay; the receipt lists them under `orphans`, and its `root` still has the id as a leaf; the rescan lists the ledger under `kept_by_design` with `match=id`, and `verified: complete_in_store` counts that as kept, not as still present; and `doctor --provenance` prints the edges as `forgotten`, each with its removal record, and passes. The removal record also names the id, for the same reason.

What this does not do: it does not hide that the event existed, from anyone who can read `.agent/.dreamd/provenance/`, an audit bundle, or a receipt. A later format may write a tombstone for the id and stop treating it as readable, but that is a plan, not shipped, and it would come with a new receipt schema.

### `dreamd proof <EVENT_ID>`

Writes the [Proof object](#proof-object) for one event id. It reads `ledger.jsonl` and `roots.jsonl` and changes nothing: no lock, no daemon. Without `--out` it prints the proof line to stdout. With `--out <PATH>` it writes the file and prints one line:

```text
$ dreamd proof evt_01ARZ3NDEKTSV4RRFFQ69G5FA1 --out proof.json
proof=proof.json event=evt_01ARZ3NDEKTSV4RRFFQ69G5FA1 root=d63a03c1… at=2026-11-28T22:26:12Z tree_size=3 signed=true
```

| Exit | When |
|---|---|
| 0 | The proof was written. |
| 1 | No proof: no stored root yet, no stored root still matches the ledger (`dreamd doctor --provenance` names why), the id is in the ledger but only after the newest valid root (the next dream cycle or forget covers it), the id is not in the ledger, or the file could not be written. |
| 2 | The argument is not an event id, or no `.agent/` store was found. |

### `dreamd audit export`

`dreamd audit export --out <DIR> [--receipt <FILE>]...` writes the [Audit bundle](#audit-bundle) for the project's store into `DIR`, which must not exist or must be empty. It reads the store and changes nothing. It prints:

```text
$ dreamd audit export --out bundle --receipt receipt.json
audit: bundle=bundle files=7 ledger_lines=5 stored_roots=3 removals=1 receipts=1 labels=12 review=0 newest_root=d63a03c1… uncovered_ledger_lines=0 signed=true key=02d7563d0d4d2dce
audit: check it with: dreamd verify --bundle bundle
```

An `audit: note …` line says when roots were left out (`roots_left_out=`) or the manifest is unsigned.

| Exit | When |
|---|---|
| 0 | The bundle was written. |
| 1 | No bundle: the store has no ledger and no stored roots yet, `DIR` is a file or a folder that is not empty, a `--receipt` is not a forget receipt or shares a file name with another, or a file could not be read or written. A bad `--receipt` is found before anything is written. |
| 2 | No `.agent/` store was found. |

### `dreamd verify`

`dreamd verify [--store <DIR> | --bundle <DIR>] [--key <HEX>]... [FILE]...` checks each FILE, a proof or a forget receipt told apart by `schema_version`, and with `--store` a copy of the provenance files, as [Verification](#verification) describes. `DIR` is a project, its `.agent/` folder, or a folder holding `ledger.jsonl`, `roots.jsonl`, `removals.jsonl` and `labels.jsonl` (a missing `removals.jsonl` or `labels.jsonl` reads as empty). It reads only, needs no project, no daemon and no key file, and makes no network call.

```text
$ dreamd verify --store . proof.json receipt.json
verify: store=./.agent/.dreamd/provenance stored_roots=3 signed_roots=3 removals=1 labels=12
verify: ok proof=proof.json event=evt_01ARZ3NDEKTSV4RRFFQ69G5FA1 root=d63a03c1… at=2026-11-28T22:26:12Z key=02d7563d0d4d2dce
verify: ok receipt=receipt.json event=evt_01ARZ3NDEKTSV4RRFFQ69G5FA2 root=d63a03c1… key=02d7563d0d4d2dce removals_line=1
verify: keys=02d7563d0d4d2dce (not pinned; pass --key <public key> to require one)
verify: ok
```

| Line | Meaning |
|---|---|
| `verify: bundle=<dir> created_at=<time> dreamd_version=<v> files=<n> newest_root=<hex> uncovered_ledger_lines=<n>` | The bundle that was read, from its manifest. |
| `verify: store=<dir> stored_roots=<n> signed_roots=<n> removals=<n> labels=<n>` | The store that was read, and what it holds. `labels` is the count of well-formed label lines. |
| `verify: ok proof=<file> …`, `verify: ok receipt=<file> …` | The file passed every check. `removals_line` names the receipt's removal record, with `--store`. |
| `verify: fault <item> reason=<reason> …` | One fault. `<item>` is `proof=<file>`, `receipt=<file>`, `file=<file>`, `store` or `bundle`. A store fault names its line (`roots_line=`, `removals_line=`) and a bundle fault its file (`file=`). Reasons: those of [Verification](#verification), the `doctor` reasons for a store (`ledger_shorter`, `bytes_changed`, `root_changed`, `bad_signature`, `unsigned_after_signed`, `removals_shorter`, `removals_changed`, `labels_shorter`, `labels_changed`, `corrupt_stored_root`, `corrupt_removal`, `removal_root_mismatch`, `corrupt_label` with `labels_line=`), the bundle reasons of [Audit bundle](#audit-bundle) (`no_manifest`, `wrong_schema`, `unsigned_manifest`, `bad_signature`, `bad_path`, `missing_file`, `file_changed`, `unlisted_file`), `unknown_file` (not a proof or receipt), `unreadable`, and `corrupt` (a proof that does not parse). |
| `verify: keys=<ids> …` | The key ids that signed what was checked, and whether `--key` pinned them. |
| `verify: ok` or `verify: <n> fault(s)` | The last line. |

| Exit | When |
|---|---|
| 0 | Nothing was flagged. |
| 1 | At least one fault, or the store could not be read. |
| 2 | Nothing to check, a `--key` that is not 64 lowercase hex, a `--store` with none of the provenance files, a `--bundle` that is not a folder, or both `--store` and `--bundle`. |

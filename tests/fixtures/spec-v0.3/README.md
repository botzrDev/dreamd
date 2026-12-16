# SPEC v0.3 draft fixtures

One fixture for each field and record the SPEC v0.3 draft adds (SPEC.md, the
sections marked *(v0.3 draft)*). `crates/dreamd-core/tests/spec_v03_fixtures.rs`
loads every one, and every hash here is the real SHA-256 of the bytes it names.

| Path | Shows |
|---|---|
| `AGENT_LEARNINGS.jsonl` | Five events: a `code` pointer, a `blob` pointer with `lines`, a whole-blob pointer (an uncommitted span), no pointer, and a pointer of an unknown kind. All five load through the v0.2 reader. |
| `source/server.rs` | The file the `code` pointer cites (lines 4-5). The fixture has no git repository, so the test hashes this file in place of the commit's copy. |
| `captures/OBSERVATIONS.jsonl` | Two observation records: `tool_output` and `span`. |
| `captures/blobs/sha256/<2>/<62>` | The two blobs, named by their SHA-256. |

Do not edit a file here without updating the hashes that name it.

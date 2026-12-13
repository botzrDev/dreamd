# Compliance map

This page maps rules that buyers and auditors ask about to what dreamd does
today. It is for the engineer or reviewer who has to answer a procurement
questionnaire about agent memory: what is kept, for how long, how it is
removed, and how someone outside can check the record.

dreamd is a tool, not a certification. Using it does not make a system
compliant with any law or standard, and this page is not legal advice. It
names each rule in a line, not its full text; read the rule itself, with your
counsel, for what applies to you. dreamd helps you **trace and remove** what
agents learn. It does not stop a bad memory from being written.

**Status** says where each feature is:

- **1.4.5**, **1.4.6**, **1.5.0**: released. 1.5.0 is the latest release and has everything the earlier ones have.
- **main**: merged, not yet in a release. It is planned for the next one.
- **Planned**: a ticket, not built. Do not count on it.

## Rules and the features that answer them

| Rule (in a line) | What dreamd does | Status |
|---|---|---|
| **GDPR Art. 17**, right to erasure: delete a person's data without undue delay when asked. | `dreamd forget <id>` removes one event from the live log, drops or rewrites the lesson that cites it, and clears dreamd's own copies under `.agent/` (decay archive, migrate backup, autosnaps and branches, index segments). It then reads `.agent/` again and prints `verified: complete_in_store` or lists each file that still holds the event. It names the git commits that keep a copy and prints a `git filter-repo` command; it never rewrites git history itself. From 1.5.0 it also reports commit messages that name the event, commits only a reflog reaches, daemon log lines and files under `.agent/` that hold part of the text, and the printed command rewrites those messages. See [provenance.md](./provenance.md#dreamd-forget-event_id). | 1.4.5, extended in 1.5.0 |
| GDPR Art. 17: show that the erasure was done. | Every forget appends a signed removal record (event id, time, ledger root, receipt hash, never content) to `provenance/removals.jsonl`. `--proof` also writes a signed `forget-receipt/1.2`: what was cleared, what remains, and what the rescan found. `dreamd doctor --provenance` lists the removal records. | 1.4.5 |
| GDPR Art. 5(1)(c) and (e), data minimization and storage limitation. | Secrets in known shapes (API keys, tokens) are redacted before an event is written, on by default (`redaction = true`, [configuration.md](./configuration.md#redaction)). Unpinned events leave the live log after 90 days (see the retention table below). There is no time-based purge of the decay archive or the provenance files. | 1.4.5 |
| **EU AI Act Art. 12**, record-keeping: a high-risk AI system logs events automatically over its lifetime, so its behavior can be traced. | Every lesson, index entry and recurrence count is an edge in an append-only provenance ledger, from the event that produced it. Each dream cycle and forget stores the ledger's Merkle root, signed with a per-user Ed25519 key, so a hand edit of the ledger shows up in `doctor --provenance`. `dreamd proof <id>` shows that an event is under a signed root. dreamd records what the agent learned; it does not log the AI system's own inputs and outputs. See [provenance.md](./provenance.md). | 1.4.5 |
| EU AI Act Arts. 19 and 26(6): keep those logs for at least six months. | The ledger, stored roots and removal records are append-only and dreamd never deletes them. How long they survive is up to your backups and disks. | 1.4.5 |
| **FINRA Rule 4511 and SEA Rule 17a-4**, books and records: preserve required records for the set period, in a form that can be produced. | `dreamd audit export --out <dir>` writes one folder with copies of the ledger, stored roots and removal records, any forget receipts you name, a README for the auditor, and a signed manifest of every file's hash. dreamd is not a 17a-4 recordkeeping system: its files sit on ordinary disk, and the key holder can rewrite and sign again. Keep the bundle in the storage your record rules require. | 1.4.6 |
| An auditor checks the record without trusting the vendor. | `dreamd verify --bundle <dir>` checks the manifest signature, that the folder holds exactly the listed files, the stored roots and the removal records, offline with no key file and no project. `--key` pins the owner's key. A bundle shows the record is intact and signed. It does not show that a removed memory is gone from every copy, that the key holder was honest, or that it is the newest record. See [provenance.md](./provenance.md#audit-bundle). | 1.4.6 |
| **CSA guidance on agent memory**: know where each memory came from, and remove a poisoned one with everything built on it. | Each lesson cites the events it came from, and `dreamd forget` follows those edges to the lesson. `source_harness` names the agent that wrote an event, but the caller asserts it and dreamd does not verify it. dreamd does not detect or block poisoned writes ([SECURITY.md](../SECURITY.md)). | 1.4.5 |
| CSA guidance: a memory's trust level is recorded and can gate recall. | Every event records the channel it came through as a trust label, and every recall hit carries a `trust` object. A team can switch on a review that holds lessons below a trust threshold until a person releases or rejects them, and a recall can set `min_trust`. A label is the channel, not the truth: any process that can read a registered client's key file can sign as it. See [provenance.md](./provenance.md#trust-labels-at-recall). | 1.6.0 |
| **Data residency and procurement**: say where memory lives and what leaves the building. | The store is files in your project's `.agent/` folder on your own host. There is no telemetry and no update check. The only outbound call is the optional LLM dream cycle, when you set a model key. [air-gapped.md](./air-gapped.md) installs dreamd with no outbound network, tested in CI with the network cut. A self-hosted model under its own name is not called in 1.4.5. | 1.4.6 (guide), 1.4.5 (binary) |
| Procurement: show whether lessons change agent behavior. | `dreamd report` counts repeat failures per cluster before and after its lesson. `dreamd holdout` runs a randomized pilot that holds back half of new lessons for a set time. See [report.md](./report.md). | 1.4.5 (report), 1.4.6 (holdout) |
| One project's agents cannot read another project's memory. | The daemon serves a project only to a caller that sends that project's token, which lives in the project's own store. An agent confined to its project folder reaches only that project's memory. A process running as the user without such a limit can still read every token and every store ([SECURITY.md](../SECURITY.md#same-user-cross-project-surface)). | 1.6.0 |

## What decay and retention keep and drop

"Decay" names two different things in dreamd. The **recency term** in recall
ranking weighs a record less as it ages (a 14-day e-folding constant). It is
computed at query time and never moves or removes anything. The **decay
pruner** runs in each dream cycle and moves old records off the live log. Only
the pruner changes what is stored. See [salience.md](./salience.md) and
[architecture.md](./architecture.md#decay).

| What | Kept | Dropped when |
|---|---|---|
| Live log (`episodic/AGENT_LEARNINGS.jsonl`), unpinned event | Until it is 90 days old | The next dream cycle after 90 days moves it to the decay archive, or `dreamd forget` removes it. Age alone decides, not salience. |
| Live log, pinned event (cited by a promoted lesson, or pinned by a writer) | Indefinitely | `dreamd forget`, or `dreamd archive --force-unpin` and then the 90-day rule. |
| Decay archive (`.dreamd/snapshots/<date>.jsonl`) | Indefinitely. dreamd moves records here and never deletes them. | `dreamd forget` removes the event's line. Nothing else does. |
| Lessons (`semantic/LESSONS.md`) | Until a dream cycle rewrites them | A cycle rewrites them, `dreamd undo-cycle` takes one cycle back, or `dreamd forget` drops or rewrites the lesson that cites a removed event. |
| Autosnaps (`snap-*` refs and objects) | The newest 20, plus the ones `HEAD` or a bisect names | Each dream cycle unlinks older refs and removes unreferenced objects more than an hour old. `dreamd forget` rewrites every object that held the event. |
| Named memory branches | Until deleted | `dreamd memory delete` removes the ref. `dreamd forget` rewrites the object. |
| Search index | Rebuilt from the log | `dreamd forget` clears the event's index segments. |
| Held lessons in a holdout pilot | Until the pilot ends (28 days by default) | The next cycle after the end serves them. `dreamd forget` removes an event from the held file. |
| Provenance ledger, stored roots, removal records | Indefinitely, append-only | Never, by design. They hold ids, cluster keys, hashes and signatures, not memory content. A forgotten event's id stays in the ledger and in its removal record. |
| Daemon log (`~/.agent/dreamd.log`, and `dreamd.log.1`) | Until you delete it. At a start, a log of 8 MiB or more is renamed to `.1`, replacing the older `.1`. | Only when you delete the lines or the file. Warning lines can hold an event id. `dreamd forget` reports the lines that hold the id and never edits the log, which every project the daemon serves writes to. |
| Git history of `.agent/` | As long as the commits exist | Only when you rewrite history. `dreamd forget` names the commits, and the ones whose message names the event's id, and prints the command. Clones and remotes keep their copies until each one rewrites. |
| Copies outside the store | Out of dreamd's reach | Agent transcripts, files an agent wrote, model providers that received the text, and your backups keep what they hold. The rescan lists working files under `.agent/` that still hold the event, for you to remove. |

**Known gaps, planned:** the git scan skips unreachable objects that no reflog
names (DMD-116 counts the commits a reflog reaches). The daemon log is reported, not edited (DMD-110), and debug stderr is not
dreamd's file: keep `DREAMD_LOG` at its default when a session may handle
secrets.

## See also

- [provenance.md](./provenance.md): the ledger, signatures, `forget`, proofs, the audit bundle.
- [air-gapped.md](./air-gapped.md): self-hosted install with no outbound network.
- [SECURITY.md](../SECURITY.md): the threat model, and what dreamd does not detect or block.

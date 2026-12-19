# dreamd roadmap

Every memory, traced. Every removal, on record. dreamd is the self-hosted record
of what your AI agents learn: one `.agent/` folder in your repo that every agent
reads and writes, with a source for each memory and a receipt for each removal.
This page is **direction, not dated commitments**: priorities move with what
design partners hit first. The day-to-day view lives in the issue tracker; this is the shape.

## Shipped in v0.1.0

- The open **`.agent/` standard**: folder layout, JSONL node schema, and
  dream-cycle semantics, specified to RFC-2119 in
  [`SPEC.md`](https://github.com/botzrDev/dreamd/blob/main/SPEC.md).
- **Cross-harness memory**: the same lessons in every coding agent you use,
  proven across **Claude Code and Cursor**, out of one repo-local store.
- **MCP server** (`search_nodes` / `append_node`) plus an **HTTP-over-UDS API**
  for direct integration.
- **Deterministic dream cycle**: clustering and consolidation of raw episodic
  events into promoted lessons. `last_updated` in `LESSONS.md` is the time of
  that run, so two runs differ by that timestamp.
- **Crash-safe durable writes**: a single writer appends each JSONL line and
  recovers a torn tail, on Linux and macOS.
- The core is **Apache-2.0** and self-hosted. Premium features may ship later.
  Running one repo does not require an account.

## Shipped in v0.1.1

- **LLM-assisted dream cycle** as an opt-in alternative to the deterministic
  default (falls back when there is no key, the cost cap trips, or `--no-llm`).
- **Semantic indexing** of `LESSONS.md` as a Tantivy document layer, still
  BM25 × salience, not embeddings.
- **Windows watch + learn**: loopback TCP + bearer token from `auth.json`.
  The dream cycle and the index were still Unix-only in that release.
- **`dreamd service`** on Linux (systemd `--user`), macOS (LaunchAgent), and
  Windows (logon scheduled task): install / start / status / restart / uninstall.

## Shipped in v1.0.0

The stable release of everything merged since v0.1.1. Recall is unchanged:
BM25 × salience.

- **Memory branches**: `dreamd memory branch | checkout | branches | delete |
  diff | bisect` over snapshots stored under `.agent/.dreamd/branches/`; every
  dream cycle also leaves a `snap-*` snapshot
  ([`docs/branching-guide.md`](docs/branching-guide.md)). Deprecated in 1.2.0
  and removed in 2.0. Branch `.agent/` with git.
- **Provenance ledger**: derivation edges recorded under
  `.agent/.dreamd/provenance/`, checked read-only by `dreamd doctor --provenance`.
  Stored roots and the forget receipt are signed from v1.4.5 (DMD-38); the
  ledger records derivation, not trust
  ([`docs/provenance.md`](docs/provenance.md)).
- **`dreamd forget <id>`**: removes one event and the lesson state that names
  it, with `--dry-run` and a `--proof` receipt (`forget-receipt/1.0`, unsigned,
  not a membership proof). The rescan of `.agent/` and the signed
  `forget-receipt/1.2` shipped in v1.4.5.
- **Recall inspection**: `dreamd blame`, `recall --without` /
  `--without-cluster`, `explain=1` citations and repeatable `exclude=` on
  `GET /api/v1/recall`, `dreamd salience-drift` and
  `GET /api/v1/observability/salience`
  ([`docs/observability.md`](docs/observability.md)).
- **Recall latency bench write-up**: the in-RAM Criterion bench plus a
  percentile printer you can run yourself
  ([`docs/benchmarks.md`](docs/benchmarks.md)). Latency only; not a
  recall-quality benchmark.
- **Groundwork that does not change recall**: an optional `vectors` cargo
  feature (off by default, not in release binaries) that only downloads a model.
  A rank-fusion helper shipped here and was later removed; recall never called it.
  `POST /api/v1/migrate` exists as a
  501 stub.

## Shipped in v1.2.0

- **Windows dream cycle and Tantivy index.** Replaces follow the Unix call
  order. The parent flush is not a power-loss proof. Learn still runs when
  that flush fails. A model lesson is kept when the log's file identity did
  not change during the call. `dreamd watch` indexes live appends. A segment
  file that is still mapped stays in the index directory until the mapping is
  gone; `dreamd doctor --repair` rebuilds that directory after the daemon
  stops. See [`docs/windows.md`](docs/windows.md).

## Shipped in v1.2.1

- **A static Linux binary.** `npx dreamd-mcp` runs on any x86_64 Linux,
  Alpine included, with no glibc requirement.
- **Fixes from the 1.2.0 torture session**, listed in
  [`CHANGELOG.md`](CHANGELOG.md).

## Shipped in v1.2.2

- **`dreamd setup` hints that work under npx.** Through `npx -y dreamd-mcp setup` the
  hints name `npx -y dreamd-mcp …`, and the card lists everything setup wrote.

## Shipped in v1.3.0

- **Recall ranking.** A multi-word query ranks the event that has the words its
  top hit lacks, and a fat `skill_action` parent no longer outweighs a more
  painful child (`SPEC.md` v0.2).
- **Recall hits carry their `id`**, and the dream cycle's git commit runs again
  and names the events it cited and pinned.
- **A client and a daemon of different versions say so**, and name the commands
  that fix it.

## Shipped in v1.3.1

- **Fixes**, listed in [`CHANGELOG.md`](CHANGELOG.md). A failed dream cycle no
  longer blocks the next one, an event's content can no longer forge a lesson,
  the first requests to a project no longer fail on the daemon's own writer
  lock, and an idle `dreamd mcp` session no longer holds a connection.

## Shipped in v1.3.2

- **Fixes**, listed in [`CHANGELOG.md`](CHANGELOG.md). `dreamd watch` opens a
  project again when `git clean -fdX` deletes its `.agent/.dreamd/`, no dreamd
  process writes into a store that replaced its own, an empty dedup key no
  longer drops learnings, and `watch` no longer deletes a file that is not a
  socket.

## Shipped in v1.4.0

- **Hardening**, listed in [`CHANGELOG.md`](CHANGELOG.md). Recall takes any
  text in one order, with `k` at most 100. Each project is redacted and
  configured by its own config, and an API key goes only to its own vendor. A
  dream cycle keeps a hand-edited `LESSONS.md` and commits only on a branch.
  Every client call to the daemon has a deadline and checks the daemon's
  version first, and `dreamd setup` keeps a repo's `AGENTS.md` loaded in
  Claude Code.

## Shipped in v1.4.1

- **Fixes**, listed in [`CHANGELOG.md`](CHANGELOG.md). In daemon mode, a
  project whose path ends in a space or tab is refused. After `update`, an
  installed `dreamd service` still starts, and one whose binary is gone is
  reported. A SIGTERM to `npm exec` for `npx -y dreamd-mcp watch` also stops
  the native daemon.

## Shipped in v1.7.0

Source receipts. Ask about something from three months ago and get the bytes it
came from. Default recall is unchanged: BM25 × salience, same hits, same order.

- **Exact recall.** `dreamd recall --exact`, `mode: "exact"` on MCP
  `search_nodes` and `mode=exact` on HTTP rank by BM25 alone, so an old detail
  is not buried by its age, and also search the decay archive and captured
  tool output.
- **Capture.** `dreamd capture` keeps redacted tool output as a content-hashed
  blob plus an observation record in `.agent/captures/`, which stays on the
  machine and is never committed. `dreamd setup` installs a Claude Code hook
  that captures Bash output and file edits as the agent works. A long output
  Claude Code cut short is stored whole from the copy it saves, or marked as
  partial when that copy can't be read.
- **Source pointers and recall tiers.** A note can carry an `x_source` pointer
  to the code lines or the blob it came from. Every hit gets a tier computed at
  recall: VERBATIM for captured bytes whose blob is intact, CITED when a
  pointer resolves, INFERRED for a lesson, REPORTED otherwise. CITED proves the
  cited lines exist unchanged, not that the note says what they say.
- **SPEC v0.3 draft** for pointers, observations, tiers and the forget rule.
- **A smaller binary** (about 1.9 MB), with rustls on the `ring` provider.
- **Fixes**, listed in [`CHANGELOG.md`](CHANGELOG.md).

## Shipped in v1.6.0

Trust labels. Every memory says which channel it came through, and a team can
hold low-trust lessons for a person. Recall is unchanged by default: BM25 ×
salience, same hits, same order.

- **Trust labels.** Each event's label evidence is recorded when it is
  written, and every recall hit and `blame` row carries a `trust` object
  computed at recall: its label, its sources, who observed them, how many
  steps of inference it is from an observation, and whether another agent
  relayed it. A label says which channel a memory came through, not that it
  is true.
- **Registered clients.** `dreamd client register` gives a harness its own
  key, and `dreamd mcp --client` signs every append with it, so its memories
  read `registered_client`.
- **An opt-in lesson review.** With `trust.review = "on"`, a lesson below
  `trust.review_min` is held in `.agent/held/` instead of promoted, until a
  person releases it (a signed endorsement) or rejects it.
- **A minimum trust label on recall.** `min_trust` on HTTP and MCP, and
  `dreamd recall --min-trust`, leave out hits below it and count them.
- **Per-project tokens.** A caller reaches a project's memory through the
  shared daemon only with that project's token.
- **Checks.** `dreamd doctor --trust`, `dreamd verify` and `dreamd audit
  export` cover the label lines and the review decisions.
- **Fixes**, listed in [`CHANGELOG.md`](CHANGELOG.md).

## Shipped in v1.5.0

Install once per user, and a forget that reaches further. Recall is unchanged:
BM25 × salience. No store migration.

- **Per-user install.** `dreamd setup` wires Claude Code and Cursor once for
  your user account, so one run serves every project with a `.agent/` store.
  `--scope project` keeps the old project files for teams that commit them.
- **Forget reaches further.** `forget` also reports the commit messages, the
  git reflog, the daemon log and files under `.agent/` that keep part of a
  forgotten memory. Its printed `git filter-repo` command now rewrites those
  commit messages too. `doctor --provenance` passes after a forget.
- **Windows.** The whole test suite passes on Windows, and the Windows CI job
  fails the run.
- **Fixes**, listed in [`CHANGELOG.md`](CHANGELOG.md).

## Shipped in v1.4.6

Audit handover. Recall is unchanged: BM25 × salience.

- **`dreamd audit export`.** One folder to hand an auditor: copies of the
  ledger, stored roots and removal records, any forget receipts named, and a
  signed manifest, checked offline with `dreamd verify --bundle`.
- **Holdout pilots.** `dreamd holdout` holds back about half of new lessons for
  a set time, and `dreamd report` compares the served and held clusters.
- **ed25519-dalek 3.0**, clearing RUSTSEC-2026-0620. Keys, signatures and
  records 1.4.5 signed are unchanged.
- **Docs**: a self-hosted and air-gapped install guide and a one-page
  compliance map.

## Shipped in v1.4.5

The trust baseline. Recall is unchanged: BM25 × salience.

- **A more complete forget.** `forget` also clears the copies dreamd keeps
  under `.agent/`, rescans `.agent/` and reports any file that still holds the
  event. It names the git commits that keep a copy, with a command you can run
  to rewrite them. Git history keeps a copy until you rewrite it.
- **Signed roots and receipts.** Each dream cycle and `forget` store the
  ledger's root, and stored roots and forget receipts are signed with a
  per-user key. A signature shows who wrote a record, not that it is true.
- **`dreamd report`.** Repeat failures per cluster, before and after its lesson.
- **`dreamd undo-cycle`.** Takes back one dream cycle and keeps every event
  appended before or after it.
- **`dreamd proof` and `dreamd verify`.** Membership proofs under a signed
  stored root, checked offline.
- **Fixes**, listed in [`CHANGELOG.md`](CHANGELOG.md).

## Next

- **Capture gaps found on Windows** (1.7.x): capture Claude Code's PowerShell
  tool, and fix the Windows MCP connection.
- **Outcome trace** (1.8): name the lessons behind a failed task.
- Hardening and fixes from design partners.
- **An OpenCode adapter** only if a design partner needs it.

## Planned for 2.0

- **Remove the deprecated surfaces**: the six `dreamd memory` subcommands
  (`branch`, `checkout`, `branches`, `delete`, `diff`, `bisect`),
  `dreamd vectors enable` and the `vectors` feature, and `dream --auto`. Each
  was deprecated in 1.2.0 (there is no 1.1.0 tag) and is removed in 2.0 (BZR-1246).

## On the roadmap, not shipped

- **Vector backend and hybrid retrieval**: lexical × vector scoring, built as
  *private derived state* over the canonical natural-language record (never a
  model-specific record on the wire; see the SPEC design principle).
- **Public recall-quality benchmark**: reproducible quality numbers you can run
  yourself (the latency bench above is shipped; quality is not).
- **Multi-agent dream cycle** and the **linter UX**: surfaces we want design
  partners to shape.
- **Cross-repo memory consolidation and governance**: delivered self-hosted
  (never multi-tenant SaaS); the first features in the paid, self-hosted tier.
- **Proofs an auditor can check (target: 2.0).** `dreamd proof` (membership
  proofs under a signed stored root) and `dreamd verify` (offline checks of
  proofs, receipts and a copied store) shipped in v1.4.5
  ([`docs/provenance.md`](docs/provenance.md)), and `dreamd audit export`
  (one signed bundle to hand over) in v1.4.6. Still to come: a standalone
  verifier crate and a WASM build.
- **Trust tiers (target: 2.0).** Trust labels, the opt-in review and the
  recall filter shipped in v1.6.0, and the four recall tiers (VERBATIM, CITED,
  REPORTED, INFERRED) in v1.7.0. Still to come: capping what a relayed memory
  can claim, and one gate that every change goes through.
- **Managed self-hosting.** A plan where we keep your dreamd servers healthy
  while they run on your own hardware, so your memory never leaves the
  building. Not offered yet.
- **Robots and edge devices.** The same traced memory for agents that run
  offline. dreamd is one local binary with no cloud dependency, which is the
  shape an offline robot needs. No robot integration ships today.

## Direction: provenance and trust

Direction, not a dated commitment. The provenance ledger
([`docs/provenance.md`](docs/provenance.md)) records which event fed which
index document and lesson, and from v1.6.0 it carries a **trust label**: label
evidence recorded when each event is written, joined along provenance edges at
recall. Two opt-in consumers read it: the lesson review and the minimum-trust
filter on recall. dreamd traces and removes; it never refuses a write because
of a label. From v1.7.0 every recall hit also carries a tier that says how
directly it is backed by its source. Next is one gate that every change goes
through, so a rule can act on a label in one place, and a cap on the tier a
relayed memory can claim.

## Principles that won't change

- The `.agent/` store is an **open standard**; the canonical record is
  **natural-language text**, portable to any model by construction.
- **No multi-tenant SaaS.** Paid features are self-hosted or locally-licensed:
  sovereignty is the bet.
- **Single-repo stays free**, Apache-2.0, forever.

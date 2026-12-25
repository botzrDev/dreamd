# dreamd

[![CI](https://github.com/botzrDev/dreamd/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/botzrDev/dreamd/actions/workflows/ci.yml?query=branch%3Amain)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/botzrDev/dreamd/badge)](https://scorecard.dev/viewer/?uri=github.com/botzrDev/dreamd)
[![OpenSSF Best Practices](https://www.bestpractices.dev/projects/17149/badge)](https://www.bestpractices.dev/projects/17149)
[![Release](https://img.shields.io/github/v/release/botzrDev/dreamd?sort=semver)](https://github.com/botzrDev/dreamd/releases/latest)
[![npm](https://img.shields.io/npm/v/dreamd-mcp?label=npm%20dreamd-mcp)](https://www.npmjs.com/package/dreamd-mcp)
[![crates.io](https://img.shields.io/crates/v/dreamd)](https://crates.io/crates/dreamd)
[![License: Apache 2.0](https://img.shields.io/badge/license-Apache_2.0-blue.svg)](./LICENSE)
![MCP-compatible](https://img.shields.io/badge/MCP-compatible-blueviolet.svg)
[![Platforms](https://img.shields.io/badge/platforms-linux%20%7C%20macOS%20%7C%20Windows-lightgrey.svg)](#platforms)

[![dreamd MCP server](https://mcprush.com/badge/dreamd-mcp/card.svg)](https://mcprush.com/to/dreamd-mcp?ref=badge)
[![botzrDev/dreamd MCP server](https://glama.ai/mcp/servers/botzrDev/dreamd/badges/score.svg)](https://glama.ai/mcp/servers/botzrDev/dreamd)

### Every memory, traced. Every removal, on record.

dreamd is the audit and trust layer for what your AI agents learn. It is self-hosted, so the record stays on your hardware, it works with any MCP-aware agent on any model, and it shows where each memory came from.

```bash
npx -y dreamd-mcp setup   # scaffold .agent/ and wire your harness once per user
```

![dreamd blame finds the memory behind a bad answer, dreamd forget removes it and writes a receipt, and the same query no longer returns it](docs/assets/blame-forget.gif)

Recorded live on dreamd 1.2.0, sped up 1.5x: `blame` finds the event behind a bad answer, `forget` removes it with a receipt, and the same query comes back without it. Tape: [docs/assets/blame-forget.tape](docs/assets/blame-forget.tape).

![dreamd recall --exact finds a 90-day-old captured detail with tier VERBATIM, and the span it names is re-read from its blob, which still hashes to its name](docs/assets/receipt.gif)

Recorded live, sped up 1.5x: exact recall finds a `docker compose ps` output captured 90 days ago, and its receipt names the blob and lines to re-read. The capture's date is moved back by the script; the bytes are untouched. Details: [docs/receipt-demo.md](docs/receipt-demo.md).

**The problem.** Coding agents now write their own memories. When one picks up a bad lesson, most teams can't tell where it came from or whether it's really gone.

**What dreamd does today.** dreamd records the source of every memory your agents write and logs every removal in a signed record, all on your own machines. The core is open source under Apache-2.0. Claude Code, Cursor, Cline and other MCP-aware agents share one `.agent/` folder in your repo:

- **Trace it.** `dreamd blame <query>` shows the stored memories behind an answer. Every lesson cites the events it came from.
- **Remove it.** `dreamd forget <event-id>` takes a memory and the lesson state built from it out of the live record and search, and writes a receipt. It does not remove every copy: earlier git commits keep one until you rewrite them, and [What works today](#what-works-today) lists the other places a copy can stay.
- **Review it.** Memory is plain JSONL and Markdown, committed with your code, so you review what agents learned in a pull request and take back a dream cycle with `dreamd undo-cycle`.

**Who it's for.** First, coding teams of about ten or more developers running several coding agents. Next, teams that run agents for other people and won't send that memory to someone else's cloud.

Self-hosted, single binary, Apache-2.0, no telemetry.

---

## Quick start

You need Node for `npx`, and a project with a root marker (`.git/`, `Cargo.toml`, `package.json` or `pyproject.toml`). In a brand-new folder, run `git init` first.

```bash
cd ~/your-project
npx -y dreamd-mcp setup

# Commit the store, so `git clean -fd` cannot delete memory (setup prints this)
git add .agent .gitignore && git commit -m "Add dreamd memory" -- .agent .gitignore
```

`.agent/` holds the memory, and only `.agent/.dreamd/` is gitignored. To keep memory out of git instead, add `.agent/` to `.gitignore`.

Reload your harness. `setup` wired the dreamd MCP server once for your user account: in `~/.claude.json` for Claude Code and `~/.cursor/mcp.json` for Cursor, so the harness spawns `npx -y dreamd-mcp` itself in every folder. Ask the agent to search memory for something it learned earlier: it calls `search_nodes` and gets each hit with the harness that wrote it.

In your next project, run `npx -y dreamd-mcp setup` again to scaffold that project's `.agent/` store. The user-level config is already wired and is left as it is. In a folder with no store, the tools answer that it is not set up.

`setup` prompts when it has a TTY. In scripts, pass `--yes --harness claude|cursor|both` (`--harness none` or `--no-write-mcp` scaffolds without touching any MCP config). For a team that commits its harness config to the repo, `--scope project` writes `.mcp.json` and `.cursor/mcp.json` in the project instead, as setup did before 1.5.0. When several agents write at once, run the shared daemon too: `npx -y dreamd-mcp watch`.

Adapters: [Claude Code](./adapters/claude-code/README.md) · [Cursor](./adapters/cursor/README.md) · [Cline](./adapters/cline/README.md)

![Claude Code saves a lesson to dreamd; OpenCode, in a fresh session, finds it with search_nodes](docs/assets/demo.gif)

Recorded live, sped up 1.5x: Claude Code writes the lesson, OpenCode reads it back through the same `.agent/` folder. Tape: [docs/assets/demo.tape](docs/assets/demo.tape).

---

## The audit loop

Say an agent keeps repeating advice you know is wrong.

```bash
# 1. Find the memories behind it
npx -y dreamd-mcp blame "deploy without tests" --explain

# 2. Check the lesson it came from and what that lesson cites
cat .agent/semantic/LESSONS.md
npx -y dreamd-mcp doctor --provenance

# 3. Preview, then remove the bad event (stop the daemon first; forget refuses while it runs)
npx -y dreamd-mcp forget evt_... --dry-run
npx -y dreamd-mcp forget evt_... --proof forget-receipt.json

# 4. Review the change like code
git diff .agent/
```

After a `forget`, the ledger keeps the removed event's id in its old edge lines, on purpose: the ledger is append-only and holds ids, never content, so it keeps the record that the event once existed. `doctor --provenance` prints those edges as `forgotten`, with the removal record that explains them, and passes ([docs/provenance.md](./docs/provenance.md#the-forgotten-id-stays-in-the-ledger)).

The npm shim does not put `dreamd` on `PATH`, so every command here runs as `npx -y dreamd-mcp <cmd>`. With a `dreamd` binary installed (see [Install](#install)), drop the prefix.

---

## Why auditable memory

Memory is the layer of an agent stack you usually can't see into. A prompt can be read and a model can be swapped, but when memory goes wrong there is rarely a way to tell what the agent believed, where that belief came from, or what else it touched.

That matters more now that memory is an attack surface. The OWASP Top 10 for Agentic Applications lists **memory and context poisoning (ASI06)**: an attacker, a bad tool result or a plain mistake plants a "fact" that the agent keeps acting on in later sessions. The defenses OWASP points to start with knowing the source of every memory and being able to remove one cleanly ([OWASP agentic top 10](https://genai.owasp.org/resource/owasp-top-10-for-agentic-applications-for-2026)).

---

## What works today

Released in **v1.6.0**, on npm (`dreamd-mcp`) and crates.io (`dreamd`). Linux, macOS and Windows. CI runs lint, test on Linux, macOS and Windows, build, a binary-size gate, an upgrade-and-forget and trust end-to-end test and DCO.

| You need to | dreamd gives you |
|---|---|
| See what drove an answer | `dreamd blame <query>` lists the stored memories behind a recall, with ids, timestamps, `skill_action`, content, layer and score. `dreamd recall --explain` prints the salience factors for each hit, and `recall --without <id>` shows the answer without a suspect memory |
| Know where a lesson came from | Every lesson in `LESSONS.md` cites the episodic events it was promoted from, and the provenance ledger records which event fed which lesson and index entry |
| Check the record is consistent | `dreamd doctor --provenance` recomputes the ledger's Merkle root, compares it with the roots each dream cycle and `forget` stored, and lists orphan, missing and corrupt edges and any stored root whose signature is missing or does not verify. Read-only |
| Remove a bad memory | `dreamd forget <event-id>` removes the event and the lesson state built from it from the live log, `LESSONS.md` and recall. It also clears the copies dreamd keeps under `.agent/` (decay archive, autosnaps and memory branches, index segments), then reads every file under `.agent/` again and prints `verified: complete_in_store`, or `verified: partial` with each file that still holds the event (exit 3). It lists the git commits whose memory files still hold the event, with a `git filter-repo` command you can run to rewrite them; dreamd never rewrites history itself. It also counts the commits whose message names the event's id, and the command takes the id off dream cycle commits' `cited:` and `pinned:` lines. That command was run on a test repository (DMD-79): it can also change files outside `.agent/` and empties whole past versions of `LESSONS.md`, as [provenance.md](./docs/provenance.md#git-history) explains. `--dry-run` shows what would change; `--proof <path>` writes a signed `forget-receipt/1.2` listing what was cleared, what remains and the places the rescan does not read |
| Review what agents learned | `.agent/` is committed with your code, and each dream cycle commits its output as `dreamd: cycle YYYY-MM-DD`. Review new lessons with `git diff` or in a pull request, and undo a cycle with `dreamd undo-cycle <commit>` |
| See whether lessons help | `dreamd report` counts repeat failures per cluster before and after its lesson ([docs/report.md](./docs/report.md)) |
| Let someone else check the record | `dreamd proof <id>` writes a membership proof under a signed stored root, and `dreamd verify` checks proofs, forget receipts and a copy of the provenance files offline, with `--key` to require your key. `dreamd audit export --out <dir>` writes one folder to hand an auditor: the ledger, stored roots and removal records, with a signed manifest, checked with `dreamd verify --bundle <dir>` ([docs/provenance.md](./docs/provenance.md#audit-bundle)) |
| Know which channel a memory came through | Every event gets a trust label when it is written, and every recall hit and `blame` row carries a `trust` object: the label, the sources it rests on, who observed them and whether another agent relayed it. `dreamd client register` gives a harness its own key so its appends read `registered_client`. Recall takes `min_trust` to leave out hits below a label, and an opt-in review holds lessons below a threshold until `dreamd review release` or `reject`. `dreamd doctor --trust` checks the label records ([docs/provenance.md](./docs/provenance.md#trust-labels-at-recall)) |
| Find an old detail and the bytes it came from | `dreamd recall --exact` ranks by BM25 alone, so a 90-day-old detail is not buried by its age, and also searches the decay archive and captured tool output. `dreamd setup` installs a Claude Code hook that keeps redacted Bash output and file edits in `.agent/captures/`, which stays on your machine and is never committed. Every hit carries a tier: `VERBATIM` for captured bytes whose blob still hashes to its name, `CITED` when the note's `x_source` pointer to code lines or a blob resolves, `INFERRED` for a lesson, `REPORTED` otherwise, and the pointer names the span to re-read ([docs/receipt-demo.md](./docs/receipt-demo.md)) |
| Read everything yourself | Plain JSONL and Markdown. `cat`, `grep` and `git log` work on every byte |

To undo a whole dream cycle, stop the daemon and run `dreamd undo-cycle <commit>` with its `dreamd: cycle` commit. It puts back the `LESSONS.md`, pins and archived events the cycle changed, keeps every event appended before or after it, and refreshes the recall index. An event `forget` removed is never brought back. `--dry-run` prints the plan. A clone or a worktree of the project has the committed memory; with a daemon running, run `dreamd init` once in it ([GUIDE §9](./GUIDE.md#9-clones-and-worktrees)).

**What dreamd does not do.**

- It does not detect or block poisoned writes, and it does not filter injected lesson content ([SECURITY.md](./SECURITY.md)).
- `source_harness` is asserted by the caller, not verified.
- Stored ledger roots and the forget receipt are signed with a per-user key in `~/.agent/provenance_key.json`. A signature shows who wrote a record, not that it is true, and the key holder can rewrite and sign again.
- A trust label says which channel a memory came through (a registered client's key, the local socket, a migration), not that it is true. Any process that can read a client's key file can sign as that client. No write is refused for a label ([docs/provenance.md](./docs/provenance.md#trust-labels-at-recall)).
- A tier says how directly a hit is backed by its source, not that it is true. `CITED` proves the cited lines exist unchanged, not that the note says what they say; `VERBATIM` proves the bytes are the ones captured, not that the tool's output was right ([docs/http-api.md](./docs/http-api.md#source-tiers)).
- `forget` does not remove every copy of a memory: git history, dream cycle commit messages, clones and remotes, agent transcripts, model providers that received the text, logs and backups can keep it. The receipt records the removal, not that every copy is gone ([docs/provenance.md](./docs/provenance.md#dreamd-forget-event_id)).

dreamd makes bad memory traceable and removable; it does not make it impossible.

**Benchmarks.** **WasTrue** tests whether a memory system updates a fact that later changes; the harness here is a scaffold and no results are published yet ([scripts/benchmark/README.md](./scripts/benchmark/README.md)). The **coding recall oracle** is a 12-episode in-repo check, not a general benchmark and not a study result. `python3 scripts/benchmark/coding_oracle.py` prints `dreamd_only=12 both=0 stuffing_only=0 neither=0 n=12`: after one `dreamd dream --no-llm`, k=32 recall packed to the same token budget found the 12 episodes that context stuffing missed.

---

## What's next

Direction, not dated commitments. Full view: [ROADMAP.md](./ROADMAP.md).

- **Capture on Windows (1.7.x).** Capture Claude Code's PowerShell tool, and fix the Windows MCP connection.
- **Outcome trace (target: 1.8).** Name the lessons behind a failed task.
- **Public benchmark.** Public recall scores for several memory systems, with predictions registered before any run, and the WasTrue results (does memory update a fact that later changed?). Then measure whether learned lessons improve task success over time.
- **Proofs an auditor can check (target: 2.0).** `dreamd proof` and `dreamd verify` shipped in 1.4.5 ([What works today](#what-works-today)). `dreamd audit export` shipped in 1.4.6 and writes one bundle to hand over. Still to come: a standalone verifier and a WASM build.
- **Trust tiers (target: 2.0).** Trust labels, registered clients, the opt-in review and `min_trust` shipped in 1.6.0 ([What works today](#what-works-today)). Recall tiers shipped in 1.7.0. Still to come: a cap on the tier a relayed memory can claim, and one gate that every promotion passes.
- **Verified removal (after 2.0).** A removal that also reaches earlier git commits and snapshots. Today `forget` reaches the live record and search, and git history keeps a copy until you rewrite it.
- **Managed self-hosting.** A plan where we keep your dreamd servers healthy while they run on your own hardware, so your memory never leaves the building. Not offered yet.
- **Vector recall.** Hybrid lexical and vector scoring, as derived state over the natural-language record.

---

## Install

### npm (recommended)

```bash
npx -y dreamd-mcp setup   # scaffold .agent/ and write the per-user harness MCP config
npx -y dreamd-mcp         # MCP server (stdio): your harness spawns this
```

The npm package downloads a prebuilt binary for Linux x86_64 and macOS. On native Windows the shim exits 1 and names WSL2. A `dreamd.exe` built from source, or taken from a GitHub release asset, runs learn, the dream cycle, and the Tantivy index there. See [docs/windows.md](./docs/windows.md). From 1.2.1 the shim forwards every `dreamd` command.

stdio is the default transport. `dreamd mcp --bind 127.0.0.1:<port>` is an opt-in Streamable HTTP server at `/mcp`. It is unauthenticated, and it is only in source builds with `--features mcp-http`. See [docs/mcp-transports.md](./docs/mcp-transports.md).

Upgrading from an earlier release: [docs/upgrading.md](./docs/upgrading.md).

### Cargo

```bash
cargo install dreamd --version ^1.6
```

That requirement installs the newest 1.6 release and skips the `0.0.0` name reservation on crates.io. Rust 1.95.0 or newer. From a git checkout, `cargo install --path crates/dreamd-cli` builds this tree; see [CONTRIBUTING.md](./CONTRIBUTING.md). If you upgrade a cargo-installed binary in place and run the daemon under the per-user service, restart it with `dreamd service restart` ([docs/install.md](./docs/install.md)).

### No outbound network

For an on-premises or air-gapped host, copy the release tarball across, check its checksum and signed provenance, and point the agent harness at the binary instead of `npx`. [docs/air-gapped.md](./docs/air-gapped.md) has the steps, tested in CI with the network cut.

---

## Privacy

No telemetry: dreamd sends no usage data anywhere. Your memory stays on your machine, with one exception: when `ANTHROPIC_API_KEY` or `OPENAI_API_KEY` is set (or a key is in `secrets.toml`), `dreamd dream` sends the episodes behind a new lesson to that provider to write it, and `--no-llm` turns this off. The only other network call is the `npx` launcher downloading the dreamd binary from GitHub releases.

---

## How agents learn

Agents write episodes (what happened, how painful it was, how important) through MCP `append_node`. The **dream cycle** clusters episodes by `skill_action` and promotes a recurring pattern into a lesson in `LESSONS.md`. You run it with `npx -y dreamd-mcp dream`. Nothing runs it on a timer, and there is no MCP tool for it. With an API key it composes the lesson with an LLM under a $0.10 per-cycle spend cap; without one it writes a deterministic lesson and makes no network call. Either way the lesson cites the events it came from, and every output is staged and committed through one redo WAL, so a crash leaves the store as it was or rolls the cycle forward.

Recall ranks episodes and lessons with BM25 × salience (age decay, pain, importance, recurrence). Recall is deliberately lexical; vector recall is not shipped ([docs/vectors.md](./docs/vectors.md)). Formula: [docs/salience.md](./docs/salience.md).

---

## What dreamd writes

Memory lives in `<project>/.agent/` and is committed with your code; only `.agent/.dreamd/` (index, daemon state, ledger) is local and gitignored. `setup` also adds a `dreamd` entry to `~/.claude.json` and `~/.cursor/mcp.json` and a dreamd block to `~/.claude/CLAUDE.md`. Every file and folder it touches, and how to uninstall: [docs/what-dreamd-writes.md](./docs/what-dreamd-writes.md).

The MCP surface is two tools (`search_nodes`, `append_node`). Everything else is CLI over the same files: [docs/cli.md](./docs/cli.md) maps every command, and `dreamd <cmd> --help` is the reference for flags.

---

## Architecture (one paragraph)

Agents talk to dreamd over MCP. On Linux and macOS the MCP server proxies to a single-writer daemon (`dreamd watch`) over HTTP on a Unix domain socket, or runs in-process when no daemon is present. On Windows it proxies to loopback `dreamd watch` and exits 2 when that daemon is down. One writer lock covers every process that writes a project. The coordinator appends to `AGENT_LEARNINGS.jsonl` and feeds a Tantivy BM25 index; recall ranks hits with the salience formula, and each hit carries `source_harness` and `skill_action`. Details: [ARCHITECTURE.md](./ARCHITECTURE.md) · [SPEC.md](./SPEC.md) · [docs/http-api.md](./docs/http-api.md). Warm recall latency (local Criterion benches) is in [PERF.md](./PERF.md).

---

## FAQ

**Other tools store memory as files too. What's different?** Files are the substrate, not the feature. dreamd adds the trace: lessons that cite their source events, a provenance ledger you can check, `blame` for any recall, and `forget` that removes an event together with the lesson state built from it.

**Does dreamd stop memory poisoning?** No. It makes a poisoned memory findable and removable, and it keeps a record. It does not screen what agents write. See [SECURITY.md](./SECURITY.md).

**Do I need Rust?** No. `npx -y dreamd-mcp` downloads a prebuilt binary for Linux x86_64 and macOS. The Linux binary is static, with no glibc requirement, and is checked on Ubuntu 20.04, Ubuntu 22.04, Debian 12 and Alpine 3.20. Rust is only needed to build from source (and for native Windows).

**Where does memory live?** In `<project>/.agent/`. The daemon state and index under `.agent/.dreamd/` are local and gitignored. You can read and edit the JSONL and Markdown by hand. To fix a line by hand, stop dreamd's writer for the project first (`dreamd watch`, or the harness session running `dreamd mcp`), edit the line, then run `dreamd doctor --repair`. Until the repair, the index keeps the old text and scores, and `dreamd doctor` reports `index_freshness: stale content`. Add new records through `append_node` or `POST /api/v1/learn`, not by writing the file.

**What if I want a full wipe?** See [Full fresh store](./docs/troubleshooting.md#how-do-i-reset-or-clear-memory). There is no `dreamd reset --all`. `dreamd uninstall` asks for `y` on a tty (`--yes` in a script) before it stops processes and clears caches. `dreamd service uninstall --purge` deletes the daemon home `~/.agent/` and never a project `.agent/` store; it refuses while `~/.agent/` holds one, which a dreamd before 1.4.0 could leave there ([docs/install.md](./docs/install.md)).

**Windows?** `dreamd watch` serves the HTTP API on loopback TCP with a bearer token from `auth.json`. Learn, the dream cycle and the Tantivy index run there. The directory flush follows the Unix call order and is not a power-loss proof. There is no prebuilt npm binary for Windows. Details: [docs/windows.md](./docs/windows.md).

**Is everything free forever?** The Apache-2.0 core is open source and free. Paid self-hosted features and a managed self-hosting plan may come later ([What's next](#whats-next)). There is no hosted SaaS: memory stays on your machines.

More: [docs/troubleshooting.md](./docs/troubleshooting.md).

---

## Platforms

Linux, macOS and Windows. Windows serves over loopback TCP. See [docs/windows.md](./docs/windows.md).

The prebuilt Linux x86_64 binary is one static build with no glibc requirement, checked on Ubuntu 20.04, Ubuntu 22.04, Debian 12 and Alpine 3.20. Linux arm64 has no prebuilt binary.

---

## Documentation

| Doc | What |
|---|---|
| [GUIDE.md](./GUIDE.md) | 20-minute walkthrough, including inspect and undo |
| [docs/README.md](./docs/README.md) | Full documentation index |
| [docs/air-gapped.md](./docs/air-gapped.md) | Self-hosted and air-gapped install, with no outbound network |
| [docs/cli.md](./docs/cli.md) | Every command, with links to its detail page |
| [docs/compliance.md](./docs/compliance.md) | One-page map from GDPR, the EU AI Act, FINRA and CSA guidance to dreamd features, and what decay and retention keep |
| [docs/provenance.md](./docs/provenance.md) | Provenance ledger format and what `doctor --provenance` checks |
| [docs/observability.md](./docs/observability.md) | Recall citations, `blame`, counterfactual recall and salience drift |
| [SECURITY.md](./SECURITY.md) | Threat model, including the lesson-injection surface |
| [docs/http-api.md](./docs/http-api.md) | REST API (Unix socket / Windows loopback TCP) |
| [docs/configuration.md](./docs/configuration.md) | TOML config and env vars |
| [docs/troubleshooting.md](./docs/troubleshooting.md) | Common failures |
| [SPEC.md](./SPEC.md) | On-disk contract |
| [docs/salience.md](./docs/salience.md) | Salience formula deep-dive |
| [ARCHITECTURE.md](./ARCHITECTURE.md) | Engineering decisions |
| [CONTRIBUTING.md](./CONTRIBUTING.md) | Dev setup and RFC process |
| [docs/what-dreamd-writes.md](./docs/what-dreamd-writes.md) | Every file and folder dreamd and `setup` write, and how to uninstall |
| [docs/upgrading.md](./docs/upgrading.md) | Upgrading from an earlier release |
| [CHANGELOG.md](./CHANGELOG.md) | Every release, with notes |

---

## About dreamd

**Mission.** dreamd makes what AI agents learn accountable. We build the self-hosted record of every memory an agent writes, so the people who run agents can see where each lesson came from and know when a bad one was removed.

**Vision.** Agents will run the world's systems, and every one of them should answer to a record its owner controls. We start with coding teams and the regulated organizations that keep their data in their own buildings, and grow into the trust layer for what agents do: open at the core, running on the customer's own hardware, owned by no model maker.

---

## Support dreamd

dreamd is open source under Apache-2.0 and built by a small team. A star on the repo helps others find it. When a memory goes wrong, a post in [Discussions](https://github.com/botzrDev/dreamd/discussions) with the `blame` output helps us fix it. Sponsorship funds core maintenance. You can sponsor dreamd on:

- [GitHub Sponsors](https://github.com/sponsors/botzrDev)
- [Patreon](https://www.patreon.com/c/dreamd_dev)
- [Ko-fi](https://ko-fi.com/dreamd_dev)

Want to shape what comes next? Talk to us about a design partnership in [Discussions](https://github.com/botzrDev/dreamd/discussions).

### Sponsors

Sponsors are listed here as they join: companies by logo and backers by name. Tiers are on [GitHub Sponsors](https://github.com/sponsors/botzrDev).

<!-- Company: <a href="URL"><img src="docs/assets/sponsors/NAME.png" alt="NAME" height="48"></a> -->

<!-- Backers: [Name](https://github.com/USERNAME), comma-separated -->

## Contributing

Bugs, questions and ideas are welcome in [Discussions](https://github.com/botzrDev/dreamd/discussions), and the core team turns them into changes, so outside pull requests are not merged; see [CONTRIBUTING.md](./CONTRIBUTING.md) for where each belongs and for building from source. By participating you agree to the [Code of Conduct](./CODE_OF_CONDUCT.md). Security reports: [SECURITY.md](./SECURITY.md), never a public thread.

## Acknowledgments

dreamd's `.agent/` folder layout, memory layers, dream cycle and the starting point for its salience score come from the pattern in [agentic-stack](https://github.com/codejunkie99/agentic-stack) (Apache-2.0). dreamd is a separate implementation in Rust and adds source tracing, signed removal receipts and exact recall.

## License

Apache-2.0. See [LICENSE](./LICENSE) and [NOTICE](./NOTICE).

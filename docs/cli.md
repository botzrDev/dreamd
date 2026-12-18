# CLI reference

`docs/dreamd.1` is the top-level list, generated from the clap definitions (`scripts/generate-man.sh`). The `dreamd-<command>(1)` labels in that file are clap's names for those subcommands. There are no separate man pages.

`dreamd --help` and `dreamd <command> --help` are the flag lists. This page is the map, plus the commands that have no other page: `status`, `score`, `setup`, `reset workspace`, and `version`.

On the npm path the shim does not put `dreamd` on `PATH`. Use `npx -y dreamd-mcp <cmd>`. From 1.2.1 it forwards every `dreamd` command, including `status`, `recall`, `score`, `archive`, and `migrate`. The 1.2.0 shim did not. See [troubleshooting.md](./troubleshooting.md).

## Commands

| Command | What it does | Detail |
|---|---|---|
| `init` | Scaffold `.agent/` and register the project. An existing `.agent/` is left as-is; if it is missing from the registry, init registers it. Refuses, exit 2, writing nothing, when the project root's `.agent/` would be the daemon home `~/.agent/` (a git repo at your home directory). `init --uninstall-project` removes the registry entry and leaves the store; `dreamd init` puts the entry back | [GUIDE.md](../GUIDE.md) §1 |
| `setup` | `init`, plus harness MCP config and next steps | [below](#setup) |
| `watch` | Foreground daemon until SIGINT/SIGTERM | [http-api.md](./http-api.md), [install.md](./install.md) |
| `mcp` | MCP server, stdio by default | [mcp-transports.md](./mcp-transports.md) |
| `dream` | Dream cycle | [GUIDE.md](../GUIDE.md) §4, [architecture.md](./architecture.md) |
| `doctor` | Health checks; `--repair` rebuilds the index and moves aside a dream-cycle WAL that cannot be parsed, and refuses while the episodic log is missing or holds no record and the index holds events (`--allow-empty-log` rebuilds anyway); `--provenance` checks the ledger. A `service_binary: missing` line, with the fix commands, means an installed `dreamd service` names a binary that is gone, and fails the run. A `state_json: not valid` line means `.agent/.dreamd/state.json` does not parse; `--repair` moves it aside and writes a fresh one. A config that does not load is one `config:` line, and the other checks run with the default settings | [provenance.md](./provenance.md), [troubleshooting.md](./troubleshooting.md) |
| `status` | Daemon liveness, project, last cycle, whether git has a commit of the episodic log, log tail | [below](#status) |
| `service` | OS supervisor for `watch` | [install.md](./install.md) |
| `recall` | Ranked search | [observability.md](./observability.md) |
| `blame` | Same ranking, smaller table, default `-k` 5 | [observability.md](./observability.md) |
| `score` | Top memories by salience, no query | [below](#score) |
| `salience-drift` | Salience histogram and 7-day drift | [observability.md](./observability.md) |
| `report` | Repeat failures per cluster, 28 days before and after its lesson, against promoted clusters that got none. Changes nothing in the store; `--json`, `--share` | [report.md](./report.md) |
| `holdout` | Start a holdout pilot or show its status: a seeded half of new lesson clusters have their lesson held back for a set time; `start --days --seed`, `status` | [report.md](./report.md#holdout-pilots) |
| `review` | The opt-in lesson review (since 1.6.0, DMD-129): `review list` prints the lessons a dream cycle held for review in `.agent/held/` because their trust label was below `trust.review_min` and changes nothing. `review release <id> --reason <text>` promotes a held lesson with an endorsement signed by the provenance key for its exact body, and commits `LESSONS.md`; `review reject <id> --reason <text>` rejects it for good. Both refuse while the daemon runs. Off by default; switch it on with `trust.review = "on"` | [provenance.md](./provenance.md#lesson-review), [configuration.md](./configuration.md#trust) |
| `doctor --trust` | Check the trust label lines and the review decisions, and report label counts and the lessons held for review (since 1.6.0) | [provenance.md](./provenance.md#dreamd-doctor---trust) |
| `proof` | Write a membership proof for one event under the newest signed stored root. Changes nothing in the store | [provenance.md](./provenance.md#dreamd-proof-event_id) |
| `verify` | Check proofs, forget receipts and a copied store's provenance files offline; `--store`, `--key` | [provenance.md](./provenance.md#dreamd-verify) |
| `memory` | Branch, checkout, diff, bisect. Deprecated; removed in 2.0 | [branching-guide.md](./branching-guide.md) |
| `forget` | Remove one event | [provenance.md](./provenance.md), [GUIDE.md](../GUIDE.md) §8 |
| `archive` | `--force-unpin` so decay can prune | [operator-handbook.md](./operator-handbook.md) |
| `migrate` | Episodic schema migrate; the only path is `1.0.0` to `1.0.0` | [migrate.md](./migrate.md) |
| `reset workspace` | Restore `working/WORKSPACE.md` | [below](#reset-workspace) |
| `vectors enable` | Download the optional model; exit 2 on the default binary. Deprecated, with the `vectors` feature; removed in 2.0 | [vectors.md](./vectors.md) |
| `uninstall` | Stop processes, unregister, clear caches. Asks for `y` on a tty; `--yes` in a script; exit 2 otherwise | [packages/dreamd-mcp/README.md](../packages/dreamd-mcp/README.md) |
| `update` | Stop processes, keep this version's cached binary and the one an installed service runs, remove the others, and print the commands that move the service to this version | same README, [install.md](./install.md#restart-is-a-bounce-not-a-reinstall) |
| `version` | Version, commit, build date, target, schema, vectors | [below](#version) |

`dream --dry` prints the `LESSONS.md` it would write and writes nothing. With the opt-in lesson review on, the preview does not apply the hold: it shows every lesson the cycle selects, including any it would hold for review. `dream --no-llm` forces the deterministic lesson and still goes through a live daemon. `dream --no-commit` skips the git commit and also skips the daemon, so do not run it while `dreamd watch` is serving that project ([troubleshooting.md](./troubleshooting.md)). `dream --auto` prints a deprecation notice (it is removed in 2.0) and still exits 2.

## status

Prints six lines, or seven while the daemon home holds a project store, plus a `service:` line at the end when an installed `dreamd service` names a binary that is gone. Exit 0 when the daemon answers, exit 1 when it does not (the lines are still printed).

```text
daemon: running | running, but version mismatch: … | not running | not responding (it accepted a connection but did not answer within 2 s)
socket: <path>
project: <root> (registered | not registered)
last_dream_cycle: <time> (<status>) | never run (<status>)
memory_in_git: no git repo | committed | ignored | not committed  (…) | error (…)
recent log: (none) | recent log (last 5 lines):
```

`running, but version mismatch: …` is a daemon of another version, which refuses every MCP call. The sentence names the daemon's version and the commands that fix it, in the form your launcher runs, and `status` exits 1. `dreamd doctor` prints the same sentence as `daemon_version: mismatch` and exits 1.

With no `.agent/` in the working directory, the project line is `project: no .agent/ store in CWD`, the cycle line is `last_dream_cycle: (no store)`, and the git line is `memory_in_git: (no store)`. `not committed` names the command that commits the store, which `git clean -fd` can otherwise delete. Off Unix the address label is `server_json`, not `socket`. This is not `dreamd service status`.

While `~/.agent/` holds a project store (an `episodic/` directory a dreamd before 1.4.0 could leave there), a seventh line comes before the log tail: `daemon_home_store: <home> holds a project store (events: N)  [WARNING: …]`. It says how to move the store, or, with `events: 0`, which directories to remove. `dreamd doctor` prints the same line and fails its run. See [troubleshooting.md](./troubleshooting.md#a-project-store-in-the-daemon-home).

When the systemd unit, LaunchAgent or scheduled task that `dreamd service install` wrote names a binary that no longer exists, such as a version an older `update` removed, a last line follows the log tail: `service: the dreamd service (<file>) runs <binary>, which no longer exists, so it cannot start. To fix it, from <project>, run …`, naming `service install` and then `service restart`. It does not change the exit code. `dreamd doctor` prints the same report as `service_binary: missing` and exits 1.

## score

`dreamd score [-n N] [--explain]` lists up to `N` documents (default 100) with no query text. Every row is scored as if BM25 were 1, so the printed `bm25` is about 1 and `score` is the salience multiplier. `--explain` adds the same factor block as `dreamd recall --explain`.

## setup

`dreamd setup` scaffolds `.agent/` and writes harness MCP config.

Since 1.5.0 it wires the harness once per user (`--scope user`, the default, DMD-73). It writes the `dreamd` entry into `~/.claude.json` (Claude Code's user-level `mcpServers`) and `~/.cursor/mcp.json`, and the dreamd block into `~/.claude/CLAUDE.md`. Every other byte of an existing `~/.claude.json` is kept: the entry is inserted, and the file is not reordered or reformatted. Every folder with a `.agent/` store then gets dreamd's tools, and a `git clean -fd` in a repo cannot disconnect them. In a folder with no store, both tools answer that the folder is not set up and name the setup command, and nothing is written. The Cursor rule stays in the project (`.cursor/rules/dreamd-recall.mdc`), because Cursor has no user-level rule file. Run setup once in each project to scaffold its store; the user-level files are then already wired and are left byte for byte.

Cursor may start a server from `~/.cursor/mcp.json` outside the project. When the working directory finds no store, `dreamd mcp` looks in the folders Cursor names in `WORKSPACE_FOLDER_PATHS` and uses the first one with a store. If Cursor answers "not set up" in a project that has one, use `--scope project` for Cursor, or the `--project-root` form in [adapters/cursor/README.md](../adapters/cursor/README.md).

`--scope project` writes the project files instead, as before 1.5.0: `.mcp.json`, `.cursor/mcp.json`, and the dreamd block in `AGENTS.md` or `CLAUDE.md`. Use it for a team that commits those files. Project files from an earlier setup are left as they are; where a project and the user config both name `dreamd`, the harness uses the project entry, and both run the same `npx -y dreamd-mcp`.

Like `init`, it refuses with exit 2 when the project root's `.agent/` would be the daemon home `~/.agent/`, before any prompt, plan line or write, `--dry-run` included. Run it in a project folder below your home directory.

With a Claude Code harness (`claude` or `both`), setup also installs a capture hook (DMD-105), at either scope: one PostToolUse entry in the project's `.claude/settings.local.json`, matcher `Bash|Edit|MultiEdit|Write`, command `dreamd capture --hook claude-code` (`npx -y dreamd-mcp capture --hook claude-code` when setup ran through npx), with `"async": true` so it never slows the agent. Every other key and hook in the file is kept; the file is rewritten as two-space JSON. A rerun leaves it byte for byte, and `--dry-run` only names it. The local file, not `.claude/settings.json`, because a committed hook would run for teammates without dreamd; setup adds `/.claude/settings.local.json` to `.gitignore` when no line ignores it. A settings file that is not valid JSON is left alone, with a `capture hook: skipped` line on stderr, and setup finishes. The card lists the hook and its Undo line. `--no-capture-hook` skips it.

What the hook stores, in `.agent/captures/` (local, gitignored, redacted with the 14 learn patterns; see `dreamd capture`):

| Tool | Kind | What is stored | Label |
|---|---|---|---|
| Bash | `tool_output` | `tool_response`'s `stdout`, then `stderr` under a `[stderr]` line | `$ ` and the command's first line |
| Edit | `diff` | `---`/`+++` header, then `old_string` as `-` lines and `new_string` as `+` lines | `Edit` and the path, relative to the session's `cwd` |
| MultiEdit | `diff` | one `@@ edit N @@` hunk per edit | `MultiEdit` and the path |
| Write | `diff` | `content` as `+` lines (the old file is not in the hook input) | `Write` and the path |

When Claude Code cut a Bash output before handing it over (past its 30,000 character default, `bashOutputMaxChars`), it saves the whole output to a file in the session's `tool-results` folder and names it in `tool_response.persistedOutputPath` with `persistedOutputSize` (since 1.7.0, DMD-262). The hook stores that file instead of the cut text when it sits in that session's `tool-results` folder and has the reported size. Otherwise it stores the part Claude Code gave, marks the record `truncated` (`by` `claude-code`, `original_bytes` the reported size), and logs why to `hook.log`; recall then shows the hit as `partial`. Other tools are not captured, and an empty output stores nothing. A capture is at most 32 MiB: longer content is cut at the last line that fits, the label ends `(truncated)`, and the record is marked `truncated` by `dreamd`. The hook prints nothing and always exits 0, because Claude Code shows any other exit to the user; a problem (input that is not JSON, a failed write) is appended to `.agent/captures/hook.log` (renamed to `hook.log.1` past 1 MiB). With no `.agent/` above the session's folder it does nothing. Each call is its own process; with or without a daemon, parallel tool calls all land, because a capture takes only the capture store's lock.

| Flag | Effect |
|---|---|
| `-y`, `--yes` | Accept defaults. Required when stdin is not a tty, except with `--dry-run`. |
| `--harness claude\|cursor\|both\|none` | Which harness to wire. Default `both`. |
| `--scope user\|project` | Where to wire it. Default `user`: `~/.claude.json`, `~/.cursor/mcp.json` and `~/.claude/CLAUDE.md`. `project`: `.mcp.json`, `.cursor/mcp.json` and the block in `AGENTS.md` or `CLAUDE.md`. |
| `--no-write-mcp` | Write no MCP config. The habit files for `--harness` (the dreamd block in `~/.claude/CLAUDE.md`, or in `CLAUDE.md` or `AGENTS.md` with `--scope project`, and the Cursor rule) are still written. For the store and `.gitignore` only, like `dreamd init`, use `--harness none`. |
| `--no-capture-hook` | Do not install the Claude Code capture hook. |
| `--force` | Replace an existing `mcpServers.dreamd` entry that does not run `npx -y dreamd-mcp`. |
| `--start-watch` | Start the daemon in the background after scaffolding. When this run starts it, the card's Undo lines name `dreamd uninstall --keep-caches`, which stops it and removes the registry entry, before the line that deletes `.agent/`. |
| `--no-start-watch` | Print the `dreamd watch` command instead (the default). |
| `--dry-run` | Print the planned actions and write nothing. It asks no questions, so it needs no `--yes` and no tty. |

## reset workspace

`dreamd reset workspace` writes `working/WORKSPACE.md` back to the scaffold text. It asks for confirmation. `--yes` skips the prompt and is required when stdin is not a tty. It does not touch the episodic log, lessons, or the daemon home.

## version

`dreamd version` prints:

```text
dreamd <semver>
  commit:  <sha>
  built:   <date>
  target:  <triple>
  schema:  1.0
  vectors: on | off
```

`schema` here is the daemon state schema (`1.0`), not the episodic record schema (`1.0.0`). `vectors` is `off` on the default build. `dreamd --version` and `-V` print one line: `dreamd <semver> (<sha> build:<date> target:<triple> schema:1.0 vectors:on|off)`.

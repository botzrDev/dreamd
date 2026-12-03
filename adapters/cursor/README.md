# dreamd — Cursor adapter

Quickstart for wiring `dreamd-mcp` into Cursor with the optional recall agent rule.

## 1. Set up the project

```bash
cd ~/your-project
npx -y dreamd-mcp setup --harness cursor
```

Scaffolds `.agent/` (via `init`) and writes the dreamd block into `~/.cursor/mcp.json`, Cursor's global config, so every project with a `.agent/` store gets dreamd. `--scope project` writes `.cursor/mcp.json` in the project instead. Add `--yes` for non-interactive shells. `npx -y dreamd-mcp init` is the scaffold-only primitive if you'd rather wire MCP by hand.

## 2. Start the daemon (recommended)

```bash
npx -y dreamd-mcp watch &
```

`watch` runs in the foreground; the `&` backgrounds it in that shell, and it stops when the shell exits. On Linux and macOS, without a daemon, MCP runs in-process. That works for single queries but can struggle on rapid consecutive `search_nodes` calls. On Windows there is no in-process server: start `dreamd watch` first or `dreamd mcp` exits 2.

## 3. MCP config

`setup --harness cursor` already wrote the global config, so skip to step 4. Wire it by hand only if you ran `--no-write-mcp` / `--harness none`.

**Global (`~/.cursor/mcp.json`):** what `setup` writes, the plain `npx -y dreamd-mcp` block. Cursor can start a global server outside the project; `dreamd mcp` then looks in the folders Cursor names in `WORKSPACE_FOLDER_PATHS` and uses the first one with a `.agent/` store. If dreamd answers "not set up" in a project that has a store, use `setup --scope project`, or [`.mcp.json.global.example`](./.mcp.json.global.example), which names one project with `--project-root`.

**Project-level:** `setup --scope project`, or copy [`.mcp.json.example`](./.mcp.json.example) into `.cursor/mcp.json`.

Or: Cursor Settings → Tools & Integrations → add MCP server.

## 4. Agent rule

`setup --harness cursor` (and `--harness both`) writes [`.cursor/rules/dreamd-recall.mdc`](./.cursor/rules/dreamd-recall.mdc) into the project. The rule applies on every task. Copy it by hand only if that write was skipped.

## 5. Reload Cursor

Open a new agent session. Confirm `dreamd` in the MCP tools list with `append_node` and `search_nodes`.

Stderr from the MCP server should show `dreamd mcp: daemon reachable at … — serving Remote (daemon proxy)` when the daemon is running. On Linux and macOS, if no daemon is running there is no default-stderr fallback line (`DREAMD_LOG=debug` logs `daemon not found … running in-process`). On Windows, `dreamd mcp` exits 2 until `dreamd watch` is up.

## 6. Verify

Ask the agent:

> What has dreamd remembered about this codebase?

**Expect:** `search_nodes` with your task as the query; results include `id`, `score`, `content`, and per-hit `metadata.skill_action` + `metadata.source_harness` (the harness that authored each learning).

To append:

> Log a learning: we pin dependency versions in the workspace `Cargo.toml`.

**Expect:** `append_node` with `source_harness: "cursor"` (required — omitting it causes a deserialization error).

## Companion docs

- [`../../docs/adapters.md`](../../docs/adapters.md) — authoring hub (MCP-first + doc-first patterns)
- [`SKILL.md`](../../SKILL.md) — shared conventions with Claude Code
- [`GUIDE.md`](../../GUIDE.md) — full walkthrough including multi-harness
- [`../claude-code/README.md`](../claude-code/README.md) — same `.agent/` folder, different harness

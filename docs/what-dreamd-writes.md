# What dreamd writes

Every file and folder dreamd and `setup` write, and whether to commit it.

| Location | Contents | Commit? |
|---|---|---|
| `<project>/.agent/` | Episodic JSONL, semantic lessons, personal prefs | **Yes** (this is the shared memory) |
| `<project>/.agent/.dreamd/` | Local index, daemon state, `config.toml`, provenance ledger, decay archive (`snapshots/`), memory branches (`branches/`) | No (gitignored by `init`); `git clean -fdX` deletes it, see [troubleshooting](./troubleshooting.md#git-clean--fdx-deleted-agentdreamd) |
| `~/.claude.json` | The `dreamd` entry under `mcpServers` (Claude Code), from `setup`. Every other byte of the file is kept | No |
| `~/.claude/CLAUDE.md` | The dreamd block that tells each Claude Code session to search memory, from `setup` | No |
| `~/.cursor/mcp.json` | The `dreamd` entry for Cursor, from `setup` | No |
| `~/.agent/registry.toml` | Which projects have a store | No |
| `~/.agent/dreamd.sock` | Daemon API socket (while running) | No |
| `~/.agent/star-asked` | Set after setup has asked for a GitHub star, once per user | No |

`setup` scaffolds the store by calling `init`, then writes the harness MCP config and the dreamd block in your user files (above). For Cursor it also writes `.cursor/rules/dreamd-recall.mdc` in the project, because Cursor has no user-level rule file. With `--scope project`, it writes `.mcp.json` and `.cursor/mcp.json` in the project instead, and for Claude Code a dreamd block in the project. With an `AGENTS.md` at the project root, the block goes there, and a missing `CLAUDE.md` becomes the one line `@AGENTS.md`, which Claude Code needs to keep loading `AGENTS.md`; a `CLAUDE.md` of your own that does not import `AGENTS.md` keeps the block instead. Without an `AGENTS.md`, the block goes into `CLAUDE.md`. Both are idempotent. To uninstall from a machine, run `npx -y dreamd-mcp uninstall`. On a tty it waits for `y`; pass `--yes` in a script. Without a tty and without `--yes` it exits 2 and changes nothing. Project `.agent/` stores are left in place. `npx -y` is npx's flag, not dreamd's `--yes`. `npx -y dreamd-mcp init --uninstall-project` drops only the registry entry; `dreamd init` puts it back and does not rewrite the store.

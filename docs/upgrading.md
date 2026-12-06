# Upgrading dreamd

## From 1.4.x

Nothing in your store changes: the record schema (`1.0.0`) and the index schema are the same, so there is no migration and no index rebuild.

1. Replace a running daemon. A client refuses a daemon of another version, so a 1.4.x `dreamd watch` left running answers every MCP call with `version mismatch`. Run `npx -y dreamd-mcp update`, then `npx -y dreamd-mcp watch` if you use the daemon. If a `dreamd service` unit runs it, also run the `service install` and `service restart` commands `update` prints. With a cargo-installed `dreamd`, stop the old daemon and run `dreamd watch`.
2. Reload your MCP harness.

Your project `.mcp.json`, `.cursor/mcp.json` and `CLAUDE.md` or `AGENTS.md` block from an earlier setup keep working as they are. To switch to the per-user install, run `npx -y dreamd-mcp setup` in a project once: it adds the `dreamd` entry to `~/.claude.json` and `~/.cursor/mcp.json` and the block to `~/.claude/CLAUDE.md`, and leaves the project files byte for byte. Where a project and the user config both name `dreamd`, the harness uses the project entry, and both run the same `npx -y dreamd-mcp`. You can then remove the `dreamd` entry and block from the project files, or keep them if your team commits them. An offline host keeps the hand-written config from [air-gapped.md](./air-gapped.md#5-point-the-agent-harness-at-the-binary): do not run a plain `setup` there.

Every release, with notes: [CHANGELOG.md](../CHANGELOG.md).

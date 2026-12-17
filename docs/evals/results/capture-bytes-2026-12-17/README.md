# Capture bytes per session (DMD-15), 2026-12-17

How much disk one real Claude Code session costs once `dreamd setup` has
installed the capture hook (DMD-105), and whether any of it lands in files git
would commit.

## Result

One real session added **73,179 bytes** to `.agent/`, all of it in
`.agent/captures/`, which git ignores. It added **0 bytes** to committed files.

| What | Bytes | Count |
| --- | ---: | ---: |
| Blobs (`captures/blobs/`) | 69,983 | 9 |
| of which Bash output | 66,068 | 6 |
| of which Edit and Write diffs | 3,915 | 3 |
| Index (`captures/OBSERVATIONS.jsonl`) | 3,136 | 9 records |
| `captures/.gitignore` (once per store) | 60 | 1 |
| `captures/.lock`, `hook.log` | 0 | |
| **Total added to `.agent/`** | **73,179** | |
| Added to committed files by the session | 0 | |
| For scale: Claude Code's own transcript of the session | 890,568 | |

The store grew from 1,327 to 74,506 bytes. The capture store is about 8% of
the size of the transcript Claude Code already keeps for the same session.

**Index growth.** `OBSERVATIONS.jsonl` is the only on-disk index of captures:
about 348 bytes per record (label, hash, size, kind, timestamps). Exact recall
indexes blobs in memory per query and stores nothing, and the project Tantivy
index never sees observations, so neither grows.

**Committed files.** `captures/` ignores itself, and `dreamd init` adds
`/.agent/captures/` to the project `.gitignore`, so a session commits nothing.
`dreamd setup` makes a one-time change to committed files: in this repository
it added 585 bytes (three `.gitignore` lines and the 8-line agent block in
`AGENTS.md`), plus an 11-byte `CLAUDE.md` where none exists. That cost does
not repeat per session.

The ticket asks to revisit the committed-or-local choice only if the store is
committed and large. It is local, so that choice stands.

## The session

- Machine: Windows 11, Claude Code signed in, PowerShell launching
  `claude -p`; Claude Code ran its Bash tool through Git Bash.
- dreamd: `dreamd 1.6.0 (64979be ... target:x86_64-pc-windows-gnu)`, built from
  main at 64979be (DMD-105 merged), not a release.
- Project: a scratch git repository holding a copy of `packages/dreamd-mcp`.
- Setup: `dreamd setup -y --harness claude --scope project --no-start-watch`,
  committed, then the session.
- Task given to the session: read the package and its tests, add a
  `node:test` file for a missing or unknown command line argument, run the
  suite, fix failures, add a README section on running tests, commit.
- Length: 44 seconds, 12 tool calls. 9 matched the hook (6 Bash, 2 Edit,
  1 Write) and all 9 were captured on the first try. The other 3 (2 Read,
  1 ToolSearch) are outside the matcher. No redactions. Suite result in the
  session: 60 passed, 0 failed, 11 skipped.

This is one short session, so read 73 KB as one data point, not an average.
Bash output dominates (94% of blob bytes), so a session that runs long builds
or test suites will store more, and one that mostly reads files will store
less. Blobs are content-addressed, so repeated identical output is stored once.

## Findings for follow-up

1. **A cut Bash output is not marked.** The largest blob is 29,969
   characters; the command's full output was 36,099. Neither the blob nor its
   record says it was cut. The likely cause is Claude Code's own Bash output
   limit (about 30,000 characters) applied before the hook sees
   `tool_response`; not confirmed.
2. **The PowerShell tool is not captured.** The matcher is
   `Bash|Edit|MultiEdit|Write`. A Windows session that uses Claude Code's
   PowerShell tool would store nothing for those calls. This session used
   Bash only.
3. **The MCP server did not connect on Windows** ("Connection closed") with
   the `npx -y dreamd-mcp` entry setup writes. Capture was unaffected because
   the hook calls `dreamd` directly. The cause was not checked; a prebuilt
   Windows binary for `dreamd-mcp` is a known gap.

## Measure your own

`scripts/measure/capture-bytes.sh [project-dir]` prints blob count and bytes,
`OBSERVATIONS.jsonl` records and bytes, `hook.log` bytes, the whole
`captures/` size, and how many capture files git would commit. Run it before
and after a session and subtract.

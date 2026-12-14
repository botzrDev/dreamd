#!/usr/bin/env bash
# Upgrade smoke test: a store and harness config written by an older dreamd,
# then the new binary on top of them.
#
# The old binary sets the project up the way 1.4.x did (`setup` writes the
# project's .mcp.json, .cursor/mcp.json and CLAUDE.md block; from 1.5.0 with
# `--scope project`), records events
# over MCP stdio, runs a dream cycle and commits the store. The new binary
# then has to: read that store (doctor, recall, doctor --provenance), wire the
# harness per user with `setup` while leaving the project files and every
# other byte of ~/.claude.json alone, append and dream on top, and forget an
# event the old binary wrote, with a receipt that `verify` accepts. From
# 1.6.0 the old events must read `legacy` (or keep the label a labelling old
# release wrote), `doctor --trust` must pass, and the daemon must mint and
# require the project token for the old store.
#
# Usage:
#
#   bash scripts/upgrade/upgrade-smoke.sh /path/to/old/dreamd /path/to/new/dreamd
#
# It runs in a temp HOME and never touches the real one. No network: no
# vendor key is set, so the dream cycle stays deterministic.
# Exit 0 when every step passed, 1 on the first failure.

set -euo pipefail

OLD_SRC="${1:-}"
NEW_SRC="${2:-}"
if [ ! -f "$OLD_SRC" ] || [ ! -f "$NEW_SRC" ]; then
  echo "usage: $0 /path/to/old/dreamd /path/to/new/dreamd" >&2
  exit 2
fi

step() { printf '\n== %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
ok() { printf 'ok: %s\n' "$*"; }

WORK="$(mktemp -d)"
cleanup() { [ -n "${KEEP_WORK:-}" ] || rm -rf "$WORK"; }
trap cleanup EXIT
export HOME="$WORK/home"
export XDG_CONFIG_HOME="$HOME/.config"
mkdir -p "$HOME/old" "$HOME/new" "$XDG_CONFIG_HOME"
install -m 0755 "$OLD_SRC" "$HOME/old/dreamd"
install -m 0755 "$NEW_SRC" "$HOME/new/dreamd"
OLD="$HOME/old/dreamd"
NEW="$HOME/new/dreamd"
unset ANTHROPIC_API_KEY OPENAI_API_KEY DREAMD_SOCK DREAMD_LAUNCHER || true

step "versions"
"$OLD" --version
"$NEW" --version

# ── 1. The old binary sets up a project ──────────────────────────────────────
step "old: setup, MCP appends, dream, commit"
PROJ="$WORK/project"
mkdir -p "$PROJ"
cd "$PROJ"
git init -q
git config user.name "upgrade test"
git config user.email "upgrade@example.invalid"
git commit -q --allow-empty -m "start"

# A ~/.claude.json with other state in it, as Claude Code keeps there.
CLAUDE_JSON_BEFORE='{
  "numStartups": 41,
  "projects": {"/elsewhere": {"allowedTools": ["Bash"], "history": []}},
  "mcpServers": {
    "other": {"command": "other-server", "args": ["--flag"]}
  },
  "tipsHistory": {"memory": 3}
}
'
printf '%s' "$CLAUDE_JSON_BEFORE" > "$HOME/.claude.json"

# From 1.5.0 a plain setup wires the user files; `--scope project` keeps the
# project files an older setup, or a team that commits them, has.
OLD_SCOPE=()
if "$OLD" setup --help 2>/dev/null | grep -q -- '--scope'; then
  OLD_SCOPE=(--scope project)
fi
"$OLD" setup --yes --harness both "${OLD_SCOPE[@]}" > "$WORK/old-setup.out"
[ -f .mcp.json ] || fail "the old setup wrote no .mcp.json"
[ -f .cursor/mcp.json ] || fail "the old setup wrote no .cursor/mcp.json"
cp .mcp.json "$WORK/mcp.json.old"
cp .cursor/mcp.json "$WORK/cursor-mcp.json.old"
ok "old setup wrote the project files"

mcp_req() { printf '{"jsonrpc":"2.0","id":%s,"method":"%s","params":%s}\n' "$1" "$2" "$3"; }
append() { # id content
  mcp_req "$1" tools/call "{\"name\":\"append_node\",\"arguments\":{\"content\":\"$2\",\"source_harness\":\"upgrade-test\",\"skill_action\":\"ops::upgrade::smoke\",\"pain\":7,\"importance\":8}}"
}
mcp_session() { # binary out appends...
  local bin="$1" out="$2"
  shift 2
  {
    mcp_req 1 initialize '{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"upgrade-smoke","version":"1"}}'
    printf '{"jsonrpc":"2.0","method":"notifications/initialized"}\n'
    local id=3
    for text in "$@"; do append "$id" "$text"; id=$((id + 1)); done
    sleep 2
    mcp_req 99 tools/call '{"name":"search_nodes","arguments":{"query":"upgrade migration rollback","k":10}}'
    sleep 3
  } | timeout 40 "$bin" mcp > "$out" 2> "$out.err" || true
  grep -q '"id":99' "$out" || { cat "$out.err" >&2; fail "$bin mcp: no search answer"; }
}
mcp_session "$OLD" "$WORK/old-mcp.out" \
  "Run the schema migration before the rollback window closes on the upgrade." \
  "Keep the old binary next to the new one until the upgrade passes its smoke test." \
  "A migration that renames a column needs a rollback script tested on a copy."
OLD_IDS="$(grep -o 'evt_[0-9A-HJKMNP-TV-Z]\{26\}' "$WORK/old-mcp.out" | sort -u)"
[ "$(printf '%s\n' "$OLD_IDS" | grep -c evt_)" -ge 3 ] || fail "the old binary returned fewer than 3 event ids"
EVT_OLD_FORGET="$(grep '"id":5' "$WORK/old-mcp.out" | grep -o 'evt_[0-9A-HJKMNP-TV-Z]\{26\}' | head -n1)"
EVT_OLD_KEEP="$(grep '"id":3' "$WORK/old-mcp.out" | grep -o 'evt_[0-9A-HJKMNP-TV-Z]\{26\}' | head -n1)"
[ -n "$EVT_OLD_FORGET" ] && [ -n "$EVT_OLD_KEEP" ] || fail "could not read the old event ids"

"$OLD" dream > "$WORK/old-dream.out"
grep -q 'ops::upgrade::smoke' .agent/semantic/LESSONS.md || fail "the old dream cycle wrote no lesson"
git add -A
git commit -q -m "old dreamd store"
ok "old binary: 3 events, a lesson, committed"

# ── 2. The new binary reads the old store ────────────────────────────────────
step "new: doctor, recall, doctor --provenance on the old store"
"$NEW" doctor > "$WORK/new-doctor.out" || { cat "$WORK/new-doctor.out" >&2; fail "new doctor failed on the old store"; }
"$NEW" recall "rollback migration" -k 5 > "$WORK/new-recall.out"
grep -q "$EVT_OLD_KEEP\|evt_" "$WORK/new-recall.out" || fail "new recall found none of the old events"
"$NEW" doctor --provenance > "$WORK/new-prov.out" || { cat "$WORK/new-prov.out" >&2; fail "new doctor --provenance failed on the old ledger"; }
ok "the new binary reads the old store and ledger"

# ── 3. The new setup wires the user files and leaves the old ones ────────────
step "new: setup at the default (user) scope"
"$NEW" setup --yes --harness both > "$WORK/new-setup.out"
cat "$WORK/new-setup.out"
cmp -s .mcp.json "$WORK/mcp.json.old" || fail "the new setup changed the project .mcp.json"
cmp -s .cursor/mcp.json "$WORK/cursor-mcp.json.old" || fail "the new setup changed .cursor/mcp.json"
grep -q '"dreamd"' "$HOME/.cursor/mcp.json" || fail "~/.cursor/mcp.json has no dreamd entry"
grep -q '<!-- dreamd:start -->' "$HOME/.claude/CLAUDE.md" || fail "~/.claude/CLAUDE.md has no dreamd block"
EXPECTED="${CLAUDE_JSON_BEFORE/'"mcpServers": {
'/'"mcpServers": {"dreamd":{"command":"npx","args":["-y","dreamd-mcp"]},
'}"
[ "$(cat "$HOME/.claude.json")" = "${EXPECTED%$'\n'}" ] || {
  diff <(printf '%s' "$EXPECTED") "$HOME/.claude.json" >&2 || true
  fail "~/.claude.json changed beyond the inserted dreamd entry"
}
ok "user files wired; project files and the rest of ~/.claude.json untouched"

cp "$HOME/.claude.json" "$WORK/claude.json.after"
cp "$HOME/.claude/CLAUDE.md" "$WORK/claude.md.after"
"$NEW" setup --yes --harness both > "$WORK/new-setup2.out"
cmp -s "$HOME/.claude.json" "$WORK/claude.json.after" || fail "a second setup changed ~/.claude.json"
cmp -s "$HOME/.claude/CLAUDE.md" "$WORK/claude.md.after" || fail "a second setup changed ~/.claude/CLAUDE.md"
ok "a second setup changes nothing"

# ── 4. The new binary writes on top of the old store ─────────────────────────
step "new: MCP appends and a dream cycle on top"
mcp_session "$NEW" "$WORK/new-mcp.out" \
  "After the upgrade, recall still returns lessons the old binary wrote about the migration." \
  "The new setup leaves the project .mcp.json from the old setup in place."
grep '"id":99' "$WORK/new-mcp.out" | grep -q "$EVT_OLD_KEEP" \
  || echo "note: the new MCP search did not rank $EVT_OLD_KEEP in its top 10"
"$NEW" dream > "$WORK/new-dream.out"
"$NEW" doctor --provenance > "$WORK/new-prov2.out" || { cat "$WORK/new-prov2.out" >&2; fail "doctor --provenance failed after the new cycle"; }
ok "new appends and a new cycle on the old store"

# ── 4b. Trust labels and the project token on the old store (1.6.0) ─────────
# The first open by the new writer gives each event the old binary wrote one
# `legacy` label line; the new appends read local_unverified. A store from
# before 1.6.0 has no project token: the daemon mints it on the first request,
# refuses that one, and answers the next that carries it. When the old
# release already labels (1.6.0 and later), its events keep the label it
# wrote (local_unverified) and the token is already there.
if "$NEW" doctor --help 2>/dev/null | grep -q -- '--trust'; then
  if "$OLD" doctor --help 2>/dev/null | grep -q -- '--trust'; then OLD_LABEL=local_unverified; else OLD_LABEL=legacy; fi
  step "new: old events read $OLD_LABEL, doctor --trust, project token"
  LABELS=.agent/.dreamd/provenance/labels.jsonl
  [ -f "$LABELS" ] || fail "the new binary wrote no labels.jsonl"
  grep "\"event_id\":\"$EVT_OLD_KEEP\"" "$LABELS" | grep -q "\"label\":\"$OLD_LABEL\"" \
    || { cat "$LABELS" >&2; fail "the old event $EVT_OLD_KEEP has no $OLD_LABEL label line"; }
  grep -q '"label":"local_unverified"' "$LABELS" || fail "no new append reads local_unverified"
  "$NEW" doctor --trust > "$WORK/new-trust.out" || { cat "$WORK/new-trust.out" >&2; fail "doctor --trust failed on the upgraded store"; }

  SOCK="$HOME/.agent/dreamd.sock"
  "$NEW" watch > "$WORK/watch.log" 2>&1 &
  WATCH_PID=$!
  trap 'kill "$WATCH_PID" 2>/dev/null || true; cleanup' EXIT
  for _ in $(seq 1 50); do [ -S "$SOCK" ] && break; sleep 0.2; done
  [ -S "$SOCK" ] || { cat "$WORK/watch.log" >&2; fail "the new dreamd watch did not bind its socket"; }
  code="$(curl -s -o /dev/null -w '%{http_code}' --unix-socket "$SOCK" -H "X-Agent-Root: $PROJ" "http://localhost/api/v1/recall?q=rollback&k=3")"
  [ "$code" = 403 ] || fail "a recall with no project token got $code, not 403"
  [ -f .agent/.dreamd/project_token ] || fail "the daemon minted no project token for the old store"
  TOKEN="$(cat .agent/.dreamd/project_token)"
  curl -s --unix-socket "$SOCK" -H "X-Agent-Root: $PROJ" -H "X-Dreamd-Project-Token: $TOKEN" \
    "http://localhost/api/v1/recall?q=rollback+migration&k=5" > "$WORK/http-recall.json"
  grep -q "\"trust\":{\"label\":\"$OLD_LABEL\"" "$WORK/http-recall.json" || { cat "$WORK/http-recall.json" >&2; fail "HTTP recall shows no $OLD_LABEL label on an old event"; }
  kill "$WATCH_PID"; wait "$WATCH_PID" 2>/dev/null || true
  trap cleanup EXIT
  for f in .agent/.dreamd/project_token .agent/.dreamd/provenance/labels.jsonl; do
    git check-ignore -q "$f" || fail "$f is not gitignored"
  done
  ok "old events read $OLD_LABEL, doctor --trust passes, the token is there and required"
fi

# ── 5. Forget an event the old binary wrote ─────────────────────────────────
step "new: forget an old event with a receipt, then verify"
"$NEW" forget "$EVT_OLD_FORGET" --proof "$WORK/receipt.json" | tee "$WORK/forget.out"
grep -q "verified: complete_in_store" "$WORK/forget.out" || fail "forget did not report complete_in_store"
grep -q "$EVT_OLD_FORGET" .agent/episodic/AGENT_LEARNINGS.jsonl && fail "the old event is still in the live log"
"$NEW" verify --store . "$WORK/receipt.json" || fail "verify refused the receipt"
ok "the old event is forgotten and the receipt verifies"

printf '\nall upgrade checks passed\n'

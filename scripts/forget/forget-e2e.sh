#!/usr/bin/env bash
# Forget, end to end: every place `dreamd forget` clears, then the git
# history rewrite it prints, run for real.
#
# One project in git. dreamd records events over MCP stdio, runs dream cycles
# that commit the store (the cycle commit message names cited and pinned
# ids), takes a memory branch, and starts and stops `dreamd watch` so the
# index is warm. Then it forgets one event that a lesson was built from and
# checks:
#
#   - the receipt: removed, cleared places, complete_in_store, the git
#     history it names, and `dreamd verify` on it with the key pinned;
#   - the live store: the log, LESSONS.md and every file under .agent/ hold
#     no trace of the id, and recall does not return it;
#   - the printed `git filter-repo` command, run as printed: afterwards no
#     commit's files or message on any branch, and no object left in the
#     repository after expiring the reflog and pruning, holds the id, while
#     the other events are all still in history.
#
# Usage:
#
#   bash scripts/forget/forget-e2e.sh /path/to/dreamd
#
# Needs git-filter-repo on PATH. Runs in a temp HOME. No network.
# Exit 0 when every check passed, 1 on the first failure.

# No pipefail: `git log ... | grep -q` closes the pipe early by design.
set -eu

BIN_SRC="${1:-}"
if [ ! -f "$BIN_SRC" ]; then
  echo "usage: $0 /path/to/dreamd" >&2
  exit 2
fi
command -v git-filter-repo >/dev/null || { echo "git-filter-repo is not installed" >&2; exit 2; }

step() { printf '\n== %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
ok() { printf 'ok: %s\n' "$*"; }

WORK="$(mktemp -d)"
WATCH_PID=
cleanup() { if [ -n "$WATCH_PID" ]; then kill "$WATCH_PID" 2>/dev/null || true; fi; [ -n "${KEEP_WORK:-}" ] || rm -rf "$WORK"; }
trap cleanup EXIT
export HOME="$WORK/home"
export XDG_CONFIG_HOME="$HOME/.config"
mkdir -p "$HOME/bin" "$XDG_CONFIG_HOME"
install -m 0755 "$BIN_SRC" "$HOME/bin/dreamd"
export PATH="$HOME/bin:$PATH"
unset ANTHROPIC_API_KEY OPENAI_API_KEY DREAMD_SOCK DREAMD_LAUNCHER || true
dreamd --version

# ── 1. A project with history ────────────────────────────────────────────────
step "project, events, dream cycles, a branch"
PROJ="$WORK/project"
mkdir -p "$PROJ"
cd "$PROJ"
git init -q -b main
git config user.name "forget test"
git config user.email "forget@example.invalid"
echo "# app" > README.md
git add README.md
git commit -q -m "start"
dreamd init > /dev/null
git add -A
git commit -q -m "add dreamd memory"

mcp_req() { printf '{"jsonrpc":"2.0","id":%s,"method":"%s","params":%s}\n' "$1" "$2" "$3"; }
append() { # id skill content
  mcp_req "$1" tools/call "{\"name\":\"append_node\",\"arguments\":{\"content\":\"$3\",\"source_harness\":\"forget-e2e\",\"skill_action\":\"$2\",\"pain\":7,\"importance\":8}}"
}
{
  mcp_req 1 initialize '{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"forget-e2e","version":"1"}}'
  printf '{"jsonrpc":"2.0","method":"notifications/initialized"}\n'
  append 3 "ops::deploy::postgres" "The Postgres deploy failed because the migration lock was held by a stale job."
  append 4 "ops::deploy::postgres" "Clear the stale migration lock in Postgres before the deploy runs the migration."
  append 5 "ops::deploy::postgres" "A stale job holding the Postgres migration lock blocks every deploy until it is killed."
  append 6 "ci::cache::rust" "The Rust CI cache key must include the lockfile hash or builds reuse stale crates."
  append 7 "ci::cache::rust" "Stale crates came back because the Rust cache key left out the lockfile hash."
  sleep 3
} | timeout 40 dreamd mcp > "$WORK/mcp.out" 2> "$WORK/mcp.err" || true
n_ids="$(grep -o 'evt_[0-9A-HJKMNP-TV-Z]\{26\}' "$WORK/mcp.out" | sort -u | wc -l)"
[ "$n_ids" -ge 5 ] || { cat "$WORK/mcp.err" >&2; fail "expected 5 event ids, got $n_ids"; }
ALL_IDS="$(grep -o 'evt_[0-9A-HJKMNP-TV-Z]\{26\}' "$WORK/mcp.out" | sort -u)"

dreamd dream > "$WORK/dream1.out"
git add -A && git commit -q -m "memory after the first cycle" || true
dreamd memory branch before-forget > /dev/null

# The event to forget: the exemplar of the Postgres lesson, so the cycle
# pinned it, a lesson was built from it and a cycle commit message names it.
EVT="$(grep -o 'dreamd:lesson id="evt_[0-9A-HJKMNP-TV-Z]\{26\}"[^>]*ops::deploy::postgres' .agent/semantic/LESSONS.md | grep -o 'evt_[0-9A-HJKMNP-TV-Z]\{26\}' | head -n1)"
[ -n "$EVT" ] || { cat .agent/semantic/LESSONS.md >&2; fail "no Postgres lesson in LESSONS.md"; }
OTHERS="$(printf '%s\n' "$ALL_IDS" | grep -v "$EVT")"
git log --all --format=%B | grep -q "$EVT" || echo "note: no commit message names $EVT"
git log --all -p | grep -q "$EVT" || fail "history does not hold $EVT before the forget"

# Warm index and a second cycle through the daemon.
dreamd watch > "$WORK/watch.log" 2>&1 &
WATCH_PID=$!
for _ in $(seq 1 50); do [ -S "$HOME/.agent/dreamd.sock" ] && break; sleep 0.2; done
[ -S "$HOME/.agent/dreamd.sock" ] || { cat "$WORK/watch.log" >&2; fail "dreamd watch did not bind its socket"; }
dreamd dream > "$WORK/dream2.out"
kill "$WATCH_PID"; wait "$WATCH_PID" 2>/dev/null || true; WATCH_PID=
git add -A && git commit -q -m "memory after the second cycle" || true
ok "5 events, 2 cycles, a memory branch, forgetting $EVT"

# ── 2. Forget ────────────────────────────────────────────────────────────────
step "forget with a receipt"
dreamd forget "$EVT" --proof "$WORK/receipt.json" > "$WORK/forget.out" 2> "$WORK/forget.err"
cat "$WORK/forget.out"
grep -q '^removed=true' "$WORK/forget.out" || fail "forget did not remove the event"
grep -q '^verified: complete_in_store' "$WORK/forget.out" || fail "forget did not report complete_in_store"
grep -q '^remaining: git_history' "$WORK/forget.out" || fail "the receipt does not name the git history"
grep -rqF "$EVT" .agent --exclude-dir=provenance && {
  grep -rlF "$EVT" .agent --exclude-dir=provenance >&2
  fail "a file under .agent/ outside the ledger still holds $EVT"
}
dreamd recall "Postgres migration lock deploy" -k 10 > "$WORK/recall.out"
grep -q "$EVT" "$WORK/recall.out" && fail "recall still returns $EVT"
KEY_HEX="$(grep -o '"public_key"[^,}]*' "$HOME/.agent/provenance_key.json" | grep -o '[0-9a-f]\{64\}' | head -n1 || true)"
if [ -n "$KEY_HEX" ]; then
  dreamd verify --store . --key "$KEY_HEX" "$WORK/receipt.json"
else
  dreamd verify --store . "$WORK/receipt.json"
fi
ok "live store clean, recall clean, receipt verifies"

# ── 3. The printed history rewrite, run as printed ───────────────────────────
step "git filter-repo, as forget printed it"
CMD="$(grep '^  git filter-repo ' "$WORK/forget.err" | sed 's/^  //')"
[ -n "$CMD" ] || { cat "$WORK/forget.err" >&2; fail "forget printed no git filter-repo command"; }
git add -A
git commit -q -m "forget one event" || true
# A working repo, not a fresh clone: filter-repo needs --force here.
eval "$CMD --force" > "$WORK/filter-repo.out" 2>&1 || { cat "$WORK/filter-repo.out" >&2; fail "the printed command failed"; }
git reflog expire --expire=now --all
git gc -q --prune=now
git log --all -p | grep -q "$EVT" && fail "a commit's files still hold $EVT after the rewrite"
git log --all --format=%B | grep -q "$EVT" && fail "a commit message still names $EVT after the rewrite"
git cat-file --batch-all-objects --batch 2>/dev/null | grep -aq "$EVT" && fail "an object in the repository still holds $EVT"
for id in $OTHERS; do
  git log --all -p | grep -q "$id" || fail "the rewrite also removed $id from history"
done
ok "history holds no trace of $EVT and keeps the other $(printf '%s\n' "$OTHERS" | wc -l) events"

step "the store after the rewrite"
dreamd doctor --provenance > "$WORK/doctor.out" || { cat "$WORK/doctor.out" >&2; fail "doctor --provenance failed after the rewrite"; }
dreamd verify --store . "$WORK/receipt.json" > /dev/null || fail "the receipt no longer verifies after the rewrite"
ok "doctor and verify pass after the rewrite"

printf '\nall forget checks passed\n'

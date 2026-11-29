#!/usr/bin/env bash
# Air-gapped install smoke test (DMD-58).
#
# Installs a dreamd binary that was copied onto the host, then runs the whole
# record loop with no outbound network: init, MCP stdio append and search,
# dream cycle, doctor --provenance, proof, forget with a receipt, and verify.
# It never downloads anything.
#
# Usage, as root, on a host where you want to prove the network is cut:
#
#   unshare --net -- bash scripts/airgap/offline-smoke.sh /path/to/dreamd
#
# `unshare --net` starts the script in a new network namespace that holds only
# a loopback interface that is down, so no packet can leave the host. The
# script checks that before it starts and refuses to run with a route out,
# unless DREAMD_AIRGAP_ALLOW_NETWORK=1 is set (for a quick local try only).
#
# Needs: bash, git, coreutils, grep, sed, timeout. No curl, no Node, no Python.
# Exit 0 when every step passed, 1 on the first failure.

set -euo pipefail

BIN_SRC="${1:-}"
if [ -z "$BIN_SRC" ] || [ ! -f "$BIN_SRC" ]; then
  echo "usage: $0 /path/to/dreamd" >&2
  exit 2
fi

step() { printf '\n== %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
ok() { printf 'ok: %s\n' "$*"; }

# ── 0. The network is cut ────────────────────────────────────────────────────
step "network check"
# Every interface except lo, from /proc so no iproute2 is needed.
ifaces="$(awk -F: 'NR>2 {gsub(/ /,"",$1); print $1}' /proc/net/dev | grep -v '^lo$' || true)"
# Any IPv4 route at all (the header line is skipped).
routes="$(awk 'NR>1' /proc/net/route)"
if [ -n "$ifaces" ] || [ -n "$routes" ]; then
  if [ "${DREAMD_AIRGAP_ALLOW_NETWORK:-}" = "1" ]; then
    echo "WARNING: this host has a network (interfaces: ${ifaces:-none}); DREAMD_AIRGAP_ALLOW_NETWORK=1 set, going on"
  else
    fail "this host has a network (interfaces: ${ifaces:-none}). Run under 'unshare --net' or on the air-gapped host"
  fi
else
  ok "no interface but lo, and no route"
fi
# A connection attempt to a public address must fail at once.
if timeout 5 bash -c 'exec 3<>/dev/tcp/140.82.112.3/443' 2>/dev/null; then
  [ "${DREAMD_AIRGAP_ALLOW_NETWORK:-}" = "1" ] || fail "a TCP connection to github.com's address succeeded"
else
  ok "outbound TCP to 140.82.112.3:443 fails"
fi

# ── 1. Install the binary ────────────────────────────────────────────────────
step "install"
WORK="$(mktemp -d)"
WATCH_PID=
cleanup() { if [ -n "$WATCH_PID" ]; then kill "$WATCH_PID" 2>/dev/null || true; fi; [ -n "${KEEP_WORK:-}" ] || rm -rf "$WORK"; }
trap cleanup EXIT
export HOME="$WORK/home"
mkdir -p "$HOME/bin" "$HOME/.config"
install -m 0755 "$BIN_SRC" "$HOME/bin/dreamd"
export PATH="$HOME/bin:$PATH"
# No key for any vendor: the dream cycle stays deterministic and makes no call.
unset ANTHROPIC_API_KEY OPENAI_API_KEY || true
dreamd --version
ok "dreamd runs from $HOME/bin/dreamd"

# ── 2. A project and its store ───────────────────────────────────────────────
step "init"
PROJ="$WORK/project"
mkdir -p "$PROJ"
cd "$PROJ"
git init -q
git config user.name "airgap test"
git config user.email "airgap@example.invalid"
git commit -q --allow-empty -m "start"
dreamd init
[ -d .agent/episodic ] || fail "dreamd init did not create .agent/episodic"
ok ".agent/ scaffolded"

# ── 3. MCP over stdio: the path an agent harness uses ────────────────────────
step "mcp stdio: initialize, tools/list, append_node x3, search_nodes"
mcp_req() { # id method params
  printf '{"jsonrpc":"2.0","id":%s,"method":"%s","params":%s}\n' "$1" "$2" "$3"
}
append() { # id content
  mcp_req "$1" tools/call "{\"name\":\"append_node\",\"arguments\":{\"content\":\"$2\",\"source_harness\":\"airgap-test\",\"skill_action\":\"ops::airgap::install\",\"pain\":7,\"importance\":8}}"
}
{
  mcp_req 1 initialize '{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"airgap-smoke","version":"1"}}'
  printf '{"jsonrpc":"2.0","method":"notifications/initialized"}\n'
  mcp_req 2 tools/list '{}'
  append 3 "Copy the release tarball and checksums.txt across on one medium and compare the sha256 before install."
  append 4 "The air-gapped host needs no npm and no npx: point the harness at the dreamd binary with args mcp."
  append 5 "Leave ANTHROPIC_API_KEY and OPENAI_API_KEY unset offline so the dream cycle stays deterministic."
  # The server answers requests concurrently, so let the appends land first.
  sleep 2
  mcp_req 6 tools/call '{"name":"search_nodes","arguments":{"query":"air-gapped harness binary","k":5}}'
  # Keep stdin open until the last answer is out, then close it.
  sleep 3
} | timeout 30 dreamd mcp > "$WORK/mcp.out" 2> "$WORK/mcp.err" || true

grep -q '"id":1' "$WORK/mcp.out" || { cat "$WORK/mcp.err" >&2; fail "no initialize answer"; }
grep -q '"append_node"' "$WORK/mcp.out" || fail "tools/list does not list append_node"
grep -q '"search_nodes"' "$WORK/mcp.out" || fail "tools/list does not list search_nodes"
n_ids="$(grep -o 'evt_[0-9A-HJKMNP-TV-Z]\{26\}' "$WORK/mcp.out" | sort -u | wc -l)"
[ "$n_ids" -ge 3 ] || { cat "$WORK/mcp.out" >&2; fail "expected 3 event ids from append_node, got $n_ids"; }
grep '"id":6' "$WORK/mcp.out" | grep -q 'evt_' || fail "search_nodes returned no event"
ok "MCP stdio answered, 3 appends, search found them"
EVT_KEEP="$(grep '"id":3' "$WORK/mcp.out" | grep -o 'evt_[0-9A-HJKMNP-TV-Z]\{26\}' | head -n1)"
EVT_FORGET="$(grep '"id":5' "$WORK/mcp.out" | grep -o 'evt_[0-9A-HJKMNP-TV-Z]\{26\}' | head -n1)"
[ -n "$EVT_KEEP" ] && [ -n "$EVT_FORGET" ] || fail "could not read the event ids"

# ── 4. Daemon mode: dreamd watch on its Unix socket ──────────────────────────
step "watch, status, dream through the daemon"
dreamd watch > "$WORK/watch.log" 2>&1 &
WATCH_PID=$!
for _ in $(seq 1 50); do
  [ -S "$HOME/.agent/dreamd.sock" ] && break
  sleep 0.2
done
[ -S "$HOME/.agent/dreamd.sock" ] || { cat "$WORK/watch.log" >&2; fail "dreamd watch did not bind its socket"; }
dreamd status
dreamd dream | tee "$WORK/dream.out"
grep -qi "deterministic\|no api key\|no key" "$WORK/dream.out" "$WORK/watch.log" "$HOME/.agent/dreamd.log" 2>/dev/null \
  || echo "note: the dream output does not name the deterministic mode"
grep -q 'ops::airgap::install' .agent/semantic/LESSONS.md || fail "LESSONS.md has no lesson for the cluster"
ok "dream cycle wrote a lesson with no network"
kill "$WATCH_PID"
wait "$WATCH_PID" 2>/dev/null || true
WATCH_PID=

# ── 5. Recall from the CLI ───────────────────────────────────────────────────
step "recall"
dreamd recall "checksums sha256" -k 3 | tee "$WORK/recall.out"
grep -q 'evt_\|lsn_' "$WORK/recall.out" || fail "recall found nothing"
ok "recall answered from the local index"

# ── 6. The record: doctor, proof, forget, verify ─────────────────────────────
step "doctor --provenance"
dreamd doctor --provenance
ok "ledger checks out before the forget"

step "proof and forget with a receipt"
dreamd proof "$EVT_KEEP" --out "$WORK/proof.json"
dreamd forget "$EVT_FORGET" --proof "$WORK/receipt.json" | tee "$WORK/forget.out"
grep -q 'verified: complete_in_store' "$WORK/forget.out" || fail "forget did not report complete_in_store"
grep -q "$EVT_FORGET" .agent/episodic/AGENT_LEARNINGS.jsonl && fail "the forgotten event is still in the live log"
ok "forget removed the event and wrote a receipt"

step "verify, offline, with the key pinned"
KEY_HEX="$(grep -o '"public_key"[^,}]*' "$HOME/.agent/provenance_key.json" | grep -o '[0-9a-f]\{64\}' | head -n1 || true)"
if [ -n "$KEY_HEX" ]; then
  dreamd verify --store . --key "$KEY_HEX" "$WORK/proof.json" "$WORK/receipt.json"
else
  echo "note: no public_key field found in provenance_key.json; verifying without --key"
  dreamd verify --store . "$WORK/proof.json" "$WORK/receipt.json"
fi
ok "proof and receipt verify against the store"

# `dreamd audit export` is not in 1.4.5; run it when the binary has it.
if dreamd audit --help >/dev/null 2>&1; then
  step "audit export and verify --bundle"
  dreamd audit export --out "$WORK/bundle" --receipt "$WORK/receipt.json"
  if [ -n "$KEY_HEX" ]; then
    dreamd verify --bundle "$WORK/bundle" --key "$KEY_HEX"
  else
    dreamd verify --bundle "$WORK/bundle"
  fi
  ok "the audit bundle verifies"
else
  echo "note: this dreamd has no audit command (added after 1.4.5); skipped the bundle check"
fi

step "done"
echo "PASS: dreamd $(dreamd --version | awk '{print $2}') installed and ran the record loop with no outbound network"

#!/usr/bin/env bash
# Trust labels, end to end, on a built binary: labels at append, labels at
# recall, the opt-in review, the minimum-trust filter, doctor, the audit
# bundle and the project token.
#
# One project in git with one registered client. Signed appends come from
# `dreamd mcp --client`, sent as parallel tool calls the way a harness sends
# them; unsigned ones come from a plain `dreamd mcp`. Three clusters:
#
#   ops::deploy::postgres  three signed events        -> promoted
#   web::auth::cookie      two signed, one unsigned   -> held, then released
#   ci::cache::rust        three unsigned events      -> held, then rejected
#
# Then it checks:
#
#   - labels.jsonl: every signed append reads registered_client (none
#     replayed), every unsigned one local_unverified;
#   - recall: trust objects with observers and relayed, `withheld` while
#     lessons are held, and `min_trust` on the CLI, over HTTP and over MCP;
#   - the review: list, release with a signed endorsement, reject, and a
#     later cycle that keeps both decisions;
#   - doctor --trust passes, the audit bundle verifies;
#   - the daemon refuses a request with no project token (403) and answers
#     one with it.
#
# Usage:
#
#   bash scripts/trust/trust-e2e.sh /path/to/dreamd
#
# Runs in a temp HOME. Needs curl. No network: no vendor key is set, so the
# dream cycle stays deterministic.
# Exit 0 when every check passed, 1 on the first failure.

# No pipefail: `... | grep -q` closes the pipe early by design.
set -eu

BIN_SRC="${1:-}"
if [ ! -f "$BIN_SRC" ]; then
  echo "usage: $0 /path/to/dreamd" >&2
  exit 2
fi
command -v curl >/dev/null || { echo "curl is not installed" >&2; exit 2; }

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
unset ANTHROPIC_API_KEY OPENAI_API_KEY DREAMD_SOCK DREAMD_LAUNCHER DREAMD_CLIENT || true
dreamd --version

LABELS=".agent/.dreamd/provenance/labels.jsonl"
SOCK="$HOME/.agent/dreamd.sock"

mcp_req() { printf '{"jsonrpc":"2.0","id":%s,"method":"%s","params":%s}\n' "$1" "$2" "$3"; }
append() { # id skill content
  mcp_req "$1" tools/call "{\"name\":\"append_node\",\"arguments\":{\"content\":\"$3\",\"source_harness\":\"trust-e2e\",\"skill_action\":\"$2\",\"pain\":7,\"importance\":8}}"
}
search() { # id query k [min_trust]
  local extra=""
  if [ -n "${4:-}" ]; then extra=",\"min_trust\":\"$4\""; fi
  mcp_req "$1" tools/call "{\"name\":\"search_nodes\",\"arguments\":{\"query\":\"$2\",\"k\":$3$extra}}"
}
# Every request is written before any answer is read, so the server handles
# the tool calls in parallel, as it does for a harness that sends several.
mcp_session() { # out [dreamd mcp args...]; requests on stdin
  local out="$1"
  shift
  cat > "$out.req"
  # The server exits on EOF, so stdin stays open until every request (and
  # initialize) has its answer, bounded by the timeout below.
  local want=$(($(grep -c '"id":' "$out.req") + 1))
  : > "$out"
  {
    mcp_req 1 initialize '{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"trust-e2e","version":"1"}}'
    printf '{"jsonrpc":"2.0","method":"notifications/initialized"}\n'
    cat "$out.req"
    for _ in $(seq 1 380); do
      [ "$(grep -c '^{"jsonrpc":"2.0","id":' "$out" || true)" -ge "$want" ] && break
      sleep 0.1
    done
  } | timeout 40 dreamd mcp "$@" > "$out" 2> "$out.err" || true
}
label_of() { grep "\"event_id\":\"$1\"" "$LABELS" | grep -o '"label":"[a-z_]*"' | head -n1 | cut -d'"' -f4; }

# ── 1. A project, a registered client, signed and unsigned appends ───────────
step "project, client, signed and unsigned appends"
PROJ="$WORK/project"
mkdir -p "$PROJ"
cd "$PROJ"
git init -q -b main
git config user.name "trust test"
git config user.email "trust@example.invalid"
git commit -q --allow-empty -m "start"
dreamd init > /dev/null
dreamd client register --name e2e-agent > "$WORK/register.out" 2>&1 || { cat "$WORK/register.out" >&2; fail "client register failed"; }
CLIENT_ID="$(grep -o 'cli_[0-9a-f]\{16\}' "$WORK/register.out" | head -n1)"
[ -n "$CLIENT_ID" ] || { cat "$WORK/register.out" >&2; fail "client register printed no id"; }

mcp_session "$WORK/signed.out" --client e2e-agent <<EOF
$(append 3 "ops::deploy::postgres" "The Postgres deploy failed because the migration lock was held by a stale job.")
$(append 4 "ops::deploy::postgres" "Clear the stale migration lock in Postgres before the deploy runs the migration.")
$(append 5 "ops::deploy::postgres" "A stale job holding the Postgres migration lock blocks every deploy until it is killed.")
$(append 6 "web::auth::cookie" "Session cookies need SameSite=Lax or the login redirect drops them.")
$(append 7 "web::auth::cookie" "The login redirect lost the session cookie until SameSite was set to Lax.")
EOF
mcp_session "$WORK/unsigned.out" <<EOF
$(append 3 "web::auth::cookie" "A cookie without SameSite=Lax is dropped on the cross-site login redirect.")
$(append 4 "ci::cache::rust" "The Rust CI cache key must include the lockfile hash or builds reuse stale crates.")
$(append 5 "ci::cache::rust" "Stale crates came back because the Rust cache key left out the lockfile hash.")
$(append 6 "ci::cache::rust" "Without the lockfile hash in the Rust cache key, CI reuses stale crates.")
EOF
SIGNED="$(grep -o 'evt_[0-9A-HJKMNP-TV-Z]\{26\}' "$WORK/signed.out" | sort -u)"
UNSIGNED="$(grep -o 'evt_[0-9A-HJKMNP-TV-Z]\{26\}' "$WORK/unsigned.out" | sort -u)"
[ "$(printf '%s\n' "$SIGNED" | grep -c evt_)" -eq 5 ] || { cat "$WORK/signed.out.err" >&2; fail "expected 5 signed event ids"; }
[ "$(printf '%s\n' "$UNSIGNED" | grep -c evt_)" -eq 4 ] || { cat "$WORK/unsigned.out.err" >&2; fail "expected 4 unsigned event ids"; }
ok "5 signed and 4 unsigned events"

# ── 2. Labels at append ──────────────────────────────────────────────────────
step "labels at append"
for id in $SIGNED; do
  got="$(label_of "$id")"
  [ "$got" = registered_client ] || { grep "$id" "$LABELS" >&2; fail "signed $id reads '$got', not registered_client"; }
done
grep -q '"client_check":"replayed"' "$LABELS" && { cat "$LABELS" >&2; fail "a parallel signed append was read as replayed"; }
for id in $UNSIGNED; do
  got="$(label_of "$id")"
  [ "$got" = local_unverified ] || { grep "$id" "$LABELS" >&2; fail "unsigned $id reads '$got', not local_unverified"; }
done
ok "signed appends read registered_client, unsigned local_unverified, none replayed"

# ── 3. Labels at recall ──────────────────────────────────────────────────────
step "labels at recall: trust, observers, relayed"
mcp_session "$WORK/recall-signed.out" --client e2e-agent <<EOF
$(search 9 "cookie SameSite login redirect" 10)
EOF
grep '"id":9' "$WORK/recall-signed.out" > "$WORK/hits.json" || { cat "$WORK/recall-signed.out.err" >&2; fail "no search answer"; }
grep -q "\\\\\"observers\\\\\":\[\\\\\"$CLIENT_ID\\\\\"\]" "$WORK/hits.json" || fail "no hit lists the registered client as its observer"
grep -q '\\"relayed\\":true' "$WORK/hits.json" || fail "no unsigned hit reads relayed for the signing client"
grep -q '\\"relayed\\":false' "$WORK/hits.json" || fail "no signed hit reads relayed=false for its own client"
ok "hits carry trust, the client as observer, and relayed"

# ── 4. The review: hold ──────────────────────────────────────────────────────
step "review on: one lesson promoted, two held"
cat > .agent/.dreamd/config.toml <<'EOF'
lesson_clusters = 3
[trust]
review = "on"
review_min = "registered_client"
EOF
dreamd dream > "$WORK/dream1.out" 2>&1 || { cat "$WORK/dream1.out" >&2; fail "dream failed"; }
dreamd review list > "$WORK/held.out"
cat "$WORK/held.out"
grep -q 'held=2' "$WORK/held.out" || fail "expected 2 held lessons"
COOKIE="$(grep 'cluster=web::auth::cookie' "$WORK/held.out" | grep -o 'lsn_evt_[0-9A-HJKMNP-TV-Z]\{26\}' | head -n1)"
CACHE="$(grep 'cluster=ci::cache::rust' "$WORK/held.out" | grep -o 'lsn_evt_[0-9A-HJKMNP-TV-Z]\{26\}' | head -n1)"
[ -n "$COOKIE" ] && [ -n "$CACHE" ] || fail "the cookie and cache lessons are not both held"
grep -q 'cluster="ops::deploy::postgres"' .agent/semantic/LESSONS.md || fail "the all-signed Postgres lesson was not promoted"
[ -f ".agent/held/$COOKIE.md" ] && [ -f ".agent/held/$CACHE.md" ] || fail "held files are missing"
dreamd recall "stale crates lockfile cache" -k 5 > /dev/null 2> "$WORK/recall-held.err"
grep -q 'withheld=2 reason=held_for_review' "$WORK/recall-held.err" || { cat "$WORK/recall-held.err" >&2; fail "recall did not report 2 withheld"; }
ok "postgres promoted; cookie and cache held; recall says withheld=2"

# ── 5. The minimum-trust filter (CLI and in-process MCP) ─────────────────────
step "min_trust on the CLI and over MCP"
dreamd recall "cookie SameSite login redirect" -k 10 --min-trust registered_client > "$WORK/min.out" 2> "$WORK/min.err"
grep -q 'filtered=1 reason=below_min_trust min_trust=registered_client' "$WORK/min.err" || { cat "$WORK/min.err" >&2; fail "recall --min-trust did not filter the unsigned cookie event"; }
for id in $UNSIGNED; do grep -q "$id" "$WORK/min.out" && fail "recall --min-trust returned unsigned $id"; done
dreamd recall "cookie SameSite login redirect" -k 10 --min-trust trusted > /dev/null 2>&1 && fail "an unknown --min-trust label was accepted"
mcp_session "$WORK/min-mcp.out" <<EOF
$(search 9 "cookie SameSite login redirect" 10 daemon)
$(search 10 "cookie SameSite login redirect" 10 trusted)
EOF
grep '"id":9' "$WORK/min-mcp.out" | grep -q '\\"results\\":\[\]' || fail "search_nodes min_trust=daemon returned hits"
grep '"id":9' "$WORK/min-mcp.out" | grep -q '\\"filtered\\":{\\"count\\":3,\\"reason\\":\\"below_min_trust\\",\\"min_trust\\":\\"daemon\\"}' \
  || { grep '"id":9' "$WORK/min-mcp.out" >&2; fail "search_nodes min_trust=daemon did not count 3 filtered"; }
grep '"id":10' "$WORK/min-mcp.out" | grep -q '"code":-32602' || { grep '"id":10' "$WORK/min-mcp.out" >&2; fail "search_nodes accepted an unknown min_trust"; }
ok "min_trust filters on the CLI and over MCP; unknown labels refused"

# ── 6. Release and reject ────────────────────────────────────────────────────
step "release the cookie lesson, reject the cache lesson"
dreamd review release "$COOKIE" --reason "checked by a person" > "$WORK/release.out" 2>&1 || { cat "$WORK/release.out" >&2; fail "review release failed"; }
dreamd review reject "$CACHE" --reason "wrong advice" > "$WORK/reject.out" 2>&1 || { cat "$WORK/reject.out" >&2; fail "review reject failed"; }
grep -q 'cluster="web::auth::cookie"' .agent/semantic/LESSONS.md || fail "the released lesson is not in LESSONS.md"
[ ! -e ".agent/held/$COOKIE.md" ] && [ ! -e ".agent/held/$CACHE.md" ] || fail "a held file is left after release or reject"
git log -1 --format=%s | grep -q "dreamd: release lesson $COOKIE" || fail "the release made no commit"
grep -q '"decision":"released".*"signature"' .agent/.dreamd/provenance/review.jsonl || fail "no signed released line"
dreamd dream > "$WORK/dream2.out" 2>&1 || { cat "$WORK/dream2.out" >&2; fail "the second dream failed"; }
dreamd review list > "$WORK/held2.out"
grep -q 'held=0' "$WORK/held2.out" || { cat "$WORK/held2.out" >&2; fail "a later cycle held a lesson again"; }
grep -q 'cluster="web::auth::cookie"' .agent/semantic/LESSONS.md || fail "a later cycle dropped the endorsed lesson"
grep -q 'cluster="ci::cache::rust"' .agent/semantic/LESSONS.md && fail "a later cycle promoted the rejected lesson"
ok "release endorsed and committed, reject final, both kept by the next cycle"

# ── 7. doctor --trust and the audit bundle ───────────────────────────────────
step "doctor --trust, audit export, verify --bundle"
dreamd doctor --trust > "$WORK/doctor.out" || { cat "$WORK/doctor.out" >&2; fail "doctor --trust failed"; }
grep -q 'trust: counter_rollback=0' "$WORK/doctor.out" || fail "doctor --trust reports a counter rollback"
grep -q 'released=1 rejected=1' "$WORK/doctor.out" || { grep '^trust' "$WORK/doctor.out" >&2; fail "doctor --trust does not count the release and the reject"; }
dreamd doctor --provenance > "$WORK/prov.out" || { cat "$WORK/prov.out" >&2; fail "doctor --provenance failed"; }
dreamd audit export --out "$WORK/bundle" > "$WORK/export.out" || { cat "$WORK/export.out" >&2; fail "audit export failed"; }
grep -q 'labels=9' "$WORK/export.out" || fail "the bundle does not hold 9 label lines"
dreamd verify --bundle "$WORK/bundle" > "$WORK/verify.out" || { cat "$WORK/verify.out" >&2; fail "verify --bundle failed"; }
grep -q '^verify: ok' "$WORK/verify.out" || fail "verify --bundle did not say ok"
ok "doctor passes, the bundle holds labels and review lines and verifies"

# ── 8. Through the daemon: the project token and min_trust over HTTP ─────────
step "daemon: project token and min_trust over HTTP"
dreamd watch > "$WORK/watch.log" 2>&1 &
WATCH_PID=$!
for _ in $(seq 1 50); do [ -S "$SOCK" ] && break; sleep 0.2; done
[ -S "$SOCK" ] || { cat "$WORK/watch.log" >&2; fail "dreamd watch did not bind its socket"; }
code="$(curl -s -o /dev/null -w '%{http_code}' --unix-socket "$SOCK" -H "X-Agent-Root: $PROJ" "http://localhost/api/v1/recall?q=postgres&k=3")"
[ "$code" = 403 ] || fail "a recall with no project token got $code, not 403"
TOKEN="$(cat .agent/.dreamd/project_token)"
curl -s --unix-socket "$SOCK" -H "X-Agent-Root: $PROJ" -H "X-Dreamd-Project-Token: $TOKEN" \
  "http://localhost/api/v1/recall?q=cookie+SameSite+login+redirect&k=10&min_trust=registered_client" > "$WORK/http.json"
grep -q '"filtered":{"count":[1-9][0-9]*,"reason":"below_min_trust","min_trust":"registered_client"}' "$WORK/http.json" \
  || { cat "$WORK/http.json" >&2; fail "HTTP min_trust did not count the unsigned cookie hit as filtered"; }
for id in $UNSIGNED; do grep -q "$id" "$WORK/http.json" && fail "HTTP min_trust returned unsigned $id"; done
kept=0
for id in $SIGNED; do grep -q "$id" "$WORK/http.json" && kept=$((kept + 1)); done
[ "$kept" -ge 1 ] || { cat "$WORK/http.json" >&2; fail "HTTP min_trust dropped every signed cookie hit"; }
code="$(curl -s -o /dev/null -w '%{http_code}' --unix-socket "$SOCK" -H "X-Agent-Root: $PROJ" -H "X-Dreamd-Project-Token: $TOKEN" "http://localhost/api/v1/recall?q=postgres&min_trust=trusted")"
[ "$code" = 400 ] || fail "an unknown HTTP min_trust got $code, not 400"
mcp_session "$WORK/daemon-mcp.out" <<EOF
$(search 9 "cookie SameSite login redirect" 10 daemon)
EOF
grep '"id":9' "$WORK/daemon-mcp.out" | grep -q '\\"min_trust\\":\\"daemon\\"' || { cat "$WORK/daemon-mcp.out.err" >&2; fail "search_nodes through the daemon did not filter"; }
kill "$WATCH_PID"; wait "$WATCH_PID" 2>/dev/null || true; WATCH_PID=
ok "403 without the token; min_trust over HTTP and through the daemon"

printf '\nall trust checks passed\n'

#!/usr/bin/env bash
# The 1.7 demo (DMD-16): "Ask it something from three months ago. Then ask
# for the receipt."
#
# Builds a throwaway project whose capture store holds the output of a
# `docker compose ps` run 90 days ago, plus three captures from today. Then it
# asks exact recall for the staging Postgres port and checks the receipt: the
# hit is the 90-day-old capture, its tier is VERBATIM, and the source span it
# names, re-read from the blob, hashes to the blob's name and holds the port.
#
#   PATH="target/release:$PATH" bash scripts/demo/receipt-demo.sh
#   DREAMD_BIN=/path/to/dreamd bash scripts/demo/receipt-demo.sh
#
# Exits 0 when every check holds, 1 when one fails.
#
# Backdating: dreamd stamps a capture with the current time and has no test
# clock, so after capturing, this script moves that one record's `timestamp`
# back 90 days (and the time part of its ULID id to match). The captured
# bytes and the blob are untouched; only the record's date changes. Nothing
# else is seeded by hand.
#
# Everything happens in a temp directory with HOME pointed inside it, so the
# caller's registry and repos are never touched. `--setup-only DIR` builds the
# store in DIR (which must not exist), prints the project path and stops; the
# terminal recording (docs/assets/receipt.tape) uses that.
set -euo pipefail

bin=${DREAMD_BIN:-$(command -v dreamd)} || { echo "dreamd not found on PATH; set DREAMD_BIN" >&2; exit 1; }
case "$bin" in /*) ;; *) bin="$PWD/$bin" ;; esac
dreamd() { "$bin" "$@"; }
command -v jq >/dev/null || { echo "jq is required" >&2; exit 1; }
if command -v sha256sum >/dev/null; then sha256() { sha256sum "$@"; }; else sha256() { shasum -a 256 "$@"; }; fi
export DREAMD_LOG=${DREAMD_LOG:-warn}

DAYS=90
QUERY="staging postgres port"
PORT=55432

setup_only=
if [ "${1:-}" = "--setup-only" ]; then
  [ -n "${2:-}" ] || { echo "usage: $0 [--setup-only DIR]" >&2; exit 2; }
  [ ! -e "$2" ] || { echo "$2 already exists" >&2; exit 2; }
  setup_only=1
  tmp=$2
  mkdir -p "$tmp"
  tmp=$(cd "$tmp" && pwd)
else
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
fi

export HOME="$tmp/home"
project="$tmp/my-api"
mkdir -p "$HOME" "$project"
cd "$project"
git init -q .
git -c user.name="dreamd demo" -c user.email="demo@dreamd.dev" commit -q --allow-empty -m init
dreamd init --quiet >/dev/null

# capture LABEL < bytes: store one capture from Claude Code, print its id.
capture() {
  dreamd capture --harness claude-code --label "$1" | sed -n 's/^captured \(obs_[0-9A-Z]*\) .*/\1/p'
}

# 90 days ago: the session that brought staging up.
old_id=$(capture "docker compose -f infra/staging.yml ps" <<'OUT'
$ docker compose -f infra/staging.yml up -d
[+] Running 3/3
 ✔ Network staging_default       Created
 ✔ Container staging-redis-1     Started
 ✔ Container staging-postgres-1  Started
$ docker compose -f infra/staging.yml ps
NAME                 IMAGE         STATUS         PORTS
staging-postgres-1   postgres:16   Up 2 seconds   0.0.0.0:55432->5432/tcp
staging-redis-1      redis:7       Up 2 seconds   0.0.0.0:16379->6379/tcp
OUT
)
[ -n "$old_id" ] || { echo "capture printed no id" >&2; exit 1; }

# Move that record back $DAYS days: its timestamp, and the 48-bit millisecond
# time in the first 10 characters of its ULID.
old_ms=$(( ($(date -u +%s) - DAYS * 86400) * 1000 ))
old_s=$(( old_ms / 1000 ))
old_ts=$(date -u -d "@$old_s" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -r "$old_s" +%Y-%m-%dT%H:%M:%SZ)
crockford=0123456789ABCDEFGHJKMNPQRSTVWXYZ
prefix= ms=$old_ms
for _ in 1 2 3 4 5 6 7 8 9 10; do prefix=${crockford:$(( ms % 32 )):1}$prefix; ms=$(( ms / 32 )); done
new_id="obs_${prefix}${old_id:14}"
obs=.agent/captures/OBSERVATIONS.jsonl
jq -c --arg id "$old_id" --arg nid "$new_id" --arg ts "$old_ts" \
  'if .id == $id then .id = $nid | .timestamp = $ts else . end' "$obs" > "$obs.tmp"
mv "$obs.tmp" "$obs"
old_id=$new_id

# Today: three unrelated captures, so the old one has company.
capture "cargo test -p api" >/dev/null <<'OUT'
running 42 tests
test db::pool::connects_with_retry ... ok
test http::health::returns_200 ... ok
test result: ok. 42 passed; 0 failed; 0 ignored; finished in 3.21s
OUT
capture "npm run dev" >/dev/null <<'OUT'
> web@0.4.0 dev
> vite
  VITE v6.0.3  ready in 412 ms
  ➜  Local:   http://localhost:5173/
OUT
capture "git log --oneline -3" >/dev/null <<'OUT'
9f1c2ab Move session store to redis
41d0e7c Add health check endpoint
c3a9b10 Pin postgres image to 16
OUT

if [ -n "$setup_only" ]; then
  printf '%s\n' "$project"
  exit 0
fi

fail() { echo "FAIL: $*" >&2; exit 1; }

printf '$ dreamd recall --exact "%s" -k 3\n' "$QUERY"
out=$(dreamd recall --exact "$QUERY" -k 3)
printf '%s\n' "$out"

row=$(printf '%s\n' "$out" | grep -m1 '^| 1 |') || fail "no hit"
IFS='|' read -r _ _ id _ _ _ age _ _ _ tier _ <<<"$row"
id=$(echo $id) age=$(echo $age) tier=$(echo $tier)
[ "$id" = "$old_id" ] || fail "top hit is $id, expected the $DAYS-day-old capture $old_id"
[ "$tier" = VERBATIM ] || fail "tier is $tier, expected VERBATIM"
awk -v a="$age" -v d="$DAYS" 'BEGIN { exit !(a >= d - 1) }' || fail "age_days is $age, expected about $DAYS"

src=$(printf '%s\n' "$out" | grep -m1 "^\[#1\] $old_id VERBATIM blob ") || fail "no source line for hit 1"
ptr=${src##* }               # <sha256>:<first>-<last>
sha=${ptr%%:*} span=${ptr#*:}
blob=".agent/captures/blobs/sha256/${sha:0:2}/${sha:2}"
[ -f "$blob" ] || fail "blob $blob is missing"

echo
echo "# The receipt: re-read lines $span of the blob, and hash the blob."
printf '$ sed -n %sp %s\n' "${span/-/,}" "$blob"
lines=$(sed -n "${span/-/,}p" "$blob")
printf '%s\n' "$lines"
printf '$ sha256sum %s\n' "$blob"
sum=$(sha256 "$blob" | cut -d' ' -f1)
printf '%s  %s\n' "$sum" "$blob"
[ "$sum" = "$sha" ] || fail "blob hashes to $sum, its name says $sha"
printf '%s\n' "$lines" | grep -q "$PORT" || fail "span $span does not hold port $PORT"

echo
echo "ok: a $DAYS-day-old capture ($old_id) answered \"$QUERY\" with tier VERBATIM;"
echo "    lines $span of its blob hash to $sha and hold port $PORT."

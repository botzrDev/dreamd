#!/bin/sh
# Report what dreamd capture has stored in one project (DMD-15).
#
# Usage: scripts/measure/capture-bytes.sh [project-dir]
#
# Prints key=value lines: blob count and bytes, OBSERVATIONS.jsonl bytes and
# records, hook.log bytes, the whole captures/ directory, and whether git
# would commit any of it. Run it before and after a session and subtract.
# Needs only POSIX sh, find, wc and (for the commit check) git.
set -eu

dir=${1:-.}
cap="$dir/.agent/captures"

if [ ! -d "$cap" ]; then
  echo "captures_dir=missing"
  exit 0
fi

# Sum file sizes with wc -c so the numbers are bytes, not disk blocks.
sum_bytes() {
  find "$@" -type f -exec wc -c {} + 2>/dev/null |
    awk '$2 != "total" { s += $1 } END { print s + 0 }'
}

blobs="$cap/blobs"
if [ -d "$blobs" ]; then
  blob_count=$(find "$blobs" -type f | wc -l | tr -d ' ')
  blob_bytes=$(sum_bytes "$blobs")
else
  blob_count=0
  blob_bytes=0
fi

obs="$cap/OBSERVATIONS.jsonl"
if [ -f "$obs" ]; then
  obs_bytes=$(wc -c < "$obs" | tr -d ' ')
  obs_records=$(wc -l < "$obs" | tr -d ' ')
else
  obs_bytes=0
  obs_records=0
fi

log="$cap/hook.log"
if [ -f "$log" ]; then
  log_bytes=$(wc -c < "$log" | tr -d ' ')
else
  log_bytes=0
fi

echo "blob_count=$blob_count"
echo "blob_bytes=$blob_bytes"
echo "observations_records=$obs_records"
echo "observations_bytes=$obs_bytes"
echo "hook_log_bytes=$log_bytes"
echo "captures_dir_bytes=$(sum_bytes "$cap")"

# What git would commit from the store: files under captures/ that are
# tracked or untracked but not ignored. Expected 0 (captures/ ignores itself).
if command -v git >/dev/null 2>&1 && git -C "$dir" rev-parse --git-dir >/dev/null 2>&1; then
  committable=$(git -C "$dir" status --porcelain --untracked-files=all -- .agent/captures | wc -l | tr -d ' ')
  echo "committable_capture_files=$committable"
else
  echo "committable_capture_files=not-a-git-repo"
fi

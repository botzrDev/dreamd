# Demo: ask it something from three months ago, then ask for the receipt

![dreamd recall --exact finds a 90-day-old captured detail with tier VERBATIM, then the span it names is re-read from the blob and the blob hashes to its name](assets/receipt.gif)

Recorded live, sped up 1.5x. Tape: [assets/receipt.tape](assets/receipt.tape).

**The scene.** Ninety days ago, a Claude Code session brought a staging stack up and ran `docker compose ps`; the capture hook (`dreamd setup`) kept that output in `.agent/captures/`. Today the question is what port staging Postgres is on.

1. `dreamd recall --exact "staging postgres port"` returns the 90-day-old capture first (`age_days` 90.0). Exact recall ranks by BM25 alone, so age does not bury it. The `sources:` line names the blob and the span the hit was read from (`blob <sha256>:1-9`), and the tier is `VERBATIM`: the blob is present and hashes to its name.
2. The receipt: `sed -n 1,9p` on that blob prints the exact lines, port `55432` included, and `sha256sum` shows the blob still hashes to the name the pointer gave.

**Run it yourself.** With a dreamd build on `PATH` (or `DREAMD_BIN` set) and `jq`:

```sh
bash scripts/demo/receipt-demo.sh
```

It builds the store in a temp directory (with `HOME` inside it, so your registry is untouched), prints the same recall and receipt, and checks them: the top hit is the old capture, its tier is `VERBATIM`, its age is about 90 days, the blob hashes to its name, and the span holds the port. It exits 1 if any check fails. To re-render the recording, run `env -u VHS_PUBLISH vhs docs/assets/receipt.tape` from the repo root (needs vhs and ttyd).

**What is staged.** The `docker compose` output is a fixture, not a real Docker run, and it is stored with `dreamd capture` the way the hook stores it. dreamd stamps a capture with the current time and has no test clock, so the script then moves that one record's `timestamp` (and the time part of its ULID id) back 90 days. The captured bytes and the blob are untouched. Everything after that is live dreamd: recall, tier, pointer and hash.

**What the receipt proves.** `VERBATIM` means the bytes recall returned are the bytes that were captured, unchanged since. It does not prove the captured output was true, and captures stay on the machine that made them: they are gitignored and never committed.

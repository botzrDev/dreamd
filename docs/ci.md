# CI/CD pipeline reference

dreamd runs six GitHub Actions workflows:

| Workflow | File | Triggers |
|---|---|---|
| **CI** | [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) | Push and PR to `main` |
| **Release** | [`.github/workflows/release.yml`](../.github/workflows/release.yml) | Version tags (`v[0-9]+.[0-9]+.[0-9]+*`, e.g. `v1.0.0`, `v0.1.0-rc.5`) |
| **Nightly** | [`.github/workflows/nightly.yml`](../.github/workflows/nightly.yml) | Daily at 06:00 UTC, or manual dispatch |
| **MCP manifest** | [`.github/workflows/mcp-manifest.yml`](../.github/workflows/mcp-manifest.yml) | Manual dispatch only |
| **CodeQL** | [`.github/workflows/codeql.yml`](../.github/workflows/codeql.yml) | Push and PR to `main`, weekly, or manual dispatch |
| **Scorecard** | [`.github/workflows/scorecard.yml`](../.github/workflows/scorecard.yml) | Push to `main`, branch-protection changes, weekly, or manual dispatch |

This document mostly covers the **CI** workflow. Contributors hit these gates on every pull request. The others are summarized [at the end](#release-workflow-tags-only).

Every Rust job installs the same pinned toolchain, `dtolnay/rust-toolchain` on its `1.95.0` branch. Every action in every workflow is pinned to a full commit SHA, with the release in a trailing comment; update the SHA and the comment together. [`rust-toolchain.toml`](../rust-toolchain.toml) pins the same `1.95.0` (with `rustfmt` and `clippy`) for local builds, so `cargo` in a checkout uses the CI compiler.

---

## Job overview

| Job | Merge gate? | One-liner |
|---|---|---|
| [Lint](#lint) | **Yes** | `cargo fmt` + `cargo clippy -D warnings` |
| [Security audit](#security-audit) | **Yes** | `cargo audit` against RustSec advisory DB |
| [License & dependency policy](#license--dependency-policy) | **Yes** | `cargo deny check` (licenses + advisories) |
| [Test](#test) | **Yes** (Linux + macOS) | `cargo test --all-features --workspace` on three OSes |
| [Windows replace probe](#test) | **Yes** | `io::tests` on Windows: the production parent-directory flush returns `Ok`, and a failure before the rename leaves the destination untouched |
| [Binary size gate](#binary-size-gate) | **Yes** | Stripped release binary must be ≤ 24 MB (25,165,824 bytes) |
| [Idle-RSS gate](#idle-rss-gate) | **Yes** | Daemon idle memory < 30 MB (Linux) |
| [Linux compatibility](#linux-compatibility) | **Yes** | The static musl release binary: no dynamic dependencies, the end-to-end smoke in Ubuntu 20.04 / 22.04, Debian 12 and Alpine containers, and the npx shim in Ubuntu 22.04 and Debian 12 |
| [Tarball build sentinel](#tarball-build-sentinel) | **Yes** | `cargo build` without `.git/` must not leak vergen sentinels |
| [DCO sign-off](#dco-sign-off) | **Yes** (PRs only) | Every commit must have `Signed-off-by` trailer |
| [MCP shim](#mcp-shim) | **Yes** | `node --test` in `packages/dreamd-mcp` |
| [Install funnel](#install-funnel) | **Yes** | `scripts/alpha/install-funnel-suite.sh` (setup / doctor / update / conflicts) |
| [Upgrade and forget](#upgrade-and-forget-end-to-end) | Once required in the branch rules | `scripts/upgrade/upgrade-smoke.sh`, `scripts/forget/forget-e2e.sh` and `scripts/trust/trust-e2e.sh` |
| [Binary size report (vectors feature)](#binary-size-reporting) | No | Informational stripped size of a `--features vectors` build; no limit |
| [Binary size (macOS)](#binary-size-reporting) | No | Informational size report |
| [Binary size (Windows)](#binary-size-reporting) | No | Informational, unstripped; `continue-on-error` |
| [Idle-RSS (macOS)](#idle-rss-macos-informational) | No | Informational `ps -o rss=` (no limit) |
| [Test coverage](#test-coverage) | No | HTML + lcov report; warnings only |
| [Alpha suite](#alpha-suite) | No (`continue-on-error`) | `scripts/alpha/alpha-suite.sh` — cross-harness append → recall against a real daemon |
| [Notify on main CI failure](#notify-on-main-ci-failure) | No | Slack webhook on `main` push failure |

Jobs marked **Yes** block merge when they fail. Informational jobs either use `continue-on-error` (Windows size, alpha) or carry no threshold, so only a build failure can turn them red (vectors size, macOS size, macOS idle-RSS, coverage).

Lint, security audit, license policy, MCP shim and DCO start immediately. Every other job declares `needs: lint`, so a red lint **skips** test, the size and RSS gates, the tarball sentinel, coverage, alpha and the install funnel — fix lint first, then read the rest.

---

## Lint

**Runs on:** `ubuntu-latest`  
**Blocks merge:** Yes

```bash
cargo fmt --all -- --check
bash scripts/check-npx-floating.sh
cargo clippy --all-targets --all-features -- -D warnings
```

Lint also runs `scripts/check-npx-floating.sh` (no hard-pinned `dreamd-mcp@` in user-facing copy). The script shells out to ripgrep and swallows its errors, so without `rg` on `PATH` it passes without checking anything. `--all-features` compiles the optional `vectors` and `mcp-http` features too; the `vectors` build downloads a prebuilt ONNX Runtime at compile time, so this needs network on a cold cache.

### Common failures

| Output | Fix |
|---|---|
| `Diff in …` from `cargo fmt` | Run `cargo fmt --all` locally and commit |
| `warning: …` from clippy | Fix the lint; CI treats warnings as errors (`-D warnings`) |

---

## Security audit

**Runs on:** `ubuntu-latest`  
**Blocks merge:** Yes

```bash
cargo install cargo-audit   # one-time
cargo audit
```

Fails when a dependency matches an advisory in the [RustSec database](https://rustsec.org/). It skips the advisories listed in `.cargo/audit.toml`. That list must match `[advisories] ignore` in `deny.toml` (which the next job reads, not this one), where each entry gives its crate version, why the risk is accepted, and when it is due for removal. One advisory is ignored today: RUSTSEC-2026-0543 (chrono 0.4.44), which marks chrono unmaintained and is not a vulnerability.

---

## License & dependency policy

**Runs on:** `ubuntu-latest`  
**Blocks merge:** Yes

```bash
cargo install cargo-deny
cargo deny check
```

Enforces license allowlist and advisory policy defined in `deny.toml`. CI pins `cargo-deny@0.19.8` — bump deliberately if upgrading.

---

## Test

**Runs on:** `ubuntu-latest`, `macos-latest`, `windows-latest`  
**Blocks merge:** Linux + macOS yes. Windows fails the run like them since DMD-75; it blocks merge once it is a required check in the branch rules

```bash
cargo test --all-features --workspace
```

Windows runs the whole suite and fails the run when a test fails (DMD-75). The crate **compiles** on Windows (AILAB-174). `dreamd watch` boots there over loopback TCP with a bearer token (AILAB-192). Learn, the dream cycle, and the Tantivy index run there. `uds` / `uds_server` / `client` stay Unix-only. `windows-replace-probe` is a required job: it runs `io::tests` and fails unless `windows_parent_flush_uses_production_open` and `injected_failure_preserves_original_and_keeps_tmp` both ran and passed.

### Reproduce a specific OS locally

You cannot run macOS CI on Linux. For Linux:

```bash
cargo test --all-features --workspace
```

---

## Binary size gate

**Runs on:** `ubuntu-latest`  
**Blocks merge:** Yes  
**Limit:** Stripped `target/release/dreamd` ≤ **24 MB** (25,165,824 bytes, NFR-2)

```bash
cargo build --release --workspace
strip target/release/dreamd
stat -c%s target/release/dreamd   # fails when > 25165824
```

This is the default-features build. CI emits a soft warning above **16 MB** (16,777,216 bytes); the current binary is over that line, so the warning fires on every run and is not a failure. Check the job summary for the measured size.

---

## Idle-RSS gate

**Runs on:** `ubuntu-latest`  
**Blocks merge:** Yes  
**Limit:** Daemon idle VmRSS < **30 MB** (NFR-1, Linux only)

```bash
cargo build --release -p dreamd
scripts/idle-rss.sh
```

The script spawns `dreamd watch` in a throwaway workspace, waits for the socket, samples `/proc/<pid>/status`, and prints MB to stdout. Override with `LIMIT_MB=30` or `SETTLE_SECS=2`. It uses your real `$HOME`: it removes `~/.agent/dreamd.sock` before starting and binds it again, so stop any `dreamd watch` of your own first (or run it with `HOME` pointed at a scratch directory).

### Idle-RSS (macOS, informational)

**Runs on:** `macos-latest`  
**Blocks merge:** No (informational; not in `notify-failure`)  
**Job:** `idle-rss-report-macos`  
**Metric:** `ps -o rss=` of the `dreamd watch` child (KiB → MB), no limit

Same build and measure commands as the Linux gate above. `scripts/idle-rss.sh` branches on `uname -s`: on Darwin it reuses the spawn / socket-readiness / 2 s settle path, samples `ps -o rss=`, prints MB, and exits 0 without comparing to `LIMIT_MB` (the env var is ignored on macOS). A build or daemon-spawn failure still fails the job; the RSS number never does. Read the value from the job's step summary and record it in `PERF.md` by hand.

`ps -o rss=` is not `phys_footprint` (Activity Monitor "Memory" uses a different accounting that excludes clean file-backed pages such as shared dylib text). The macOS number is recorded on its own and is not compared to the Linux 30 MB gate; a macOS threshold will be calibrated from the observed value + 20% headroom on a later ticket (AILAB-176).

---

## Linux compatibility

**Runs on:** `ubuntu-latest`  
**Blocks merge:** Yes  
**Job:** `linux-compat`

The `linux-x86_64` release asset, which the `dreamd-mcp` shim downloads, is the static `x86_64-unknown-linux-musl` build (BZR-1438). A glibc build on `ubuntu-latest` needs the runner's glibc (2.39 on Ubuntu 24.04), so it did not start on Ubuntu 22.04, Debian 12, Amazon Linux 2023 or RHEL 9. This job builds the release binary exactly as `release.yml` does, checks its size against the 24 MB limit, and runs `scripts/linux-compat.sh` on it. The release workflow runs the same script on the musl build before it packages the tarball.

`scripts/linux-compat.sh <path-to-dreamd>` checks, in order, and stops at the first failure:

1. **Static.** `readelf` finds no program interpreter and no `NEEDED` entries.
2. **Smoke.** In each of `IMAGES` (default `ubuntu:20.04 ubuntu:22.04 debian:12 alpine:3.20`), with `--network none`, `scripts/linux-compat-smoke.sh` runs `--version`, `init`, `watch` (socket within 10 s, idle VmRSS ≤ `RSS_LIMIT_KIB`, default 30720, SIGTERM exit 0), an in-process `dreamd mcp` `append_node`, a `search_nodes` in a second session that finds it, and checks that the episodic log has one line.
3. **Shim.** In each of `SHIM_IMAGES` (default `ubuntu:22.04 debian:12`), with `--network none`, the shim from `packages/dreamd-mcp` runs `version` against a copy of its manifest that carries the binary's sha256 and a seeded cache, using the host's `node`.

Run it locally with docker and a musl build:

```bash
rustup target add x86_64-unknown-linux-musl   # and: sudo apt-get install musl-tools
cargo build --release --target x86_64-unknown-linux-musl
strip target/x86_64-unknown-linux-musl/release/dreamd
scripts/linux-compat.sh target/x86_64-unknown-linux-musl/release/dreamd
```

It writes only to a `mktemp -d` directory and never touches your own dreamd home or the repo's `manifest.json`.

---

## Tarball build sentinel

**Runs on:** `ubuntu-latest`  
**Blocks merge:** Yes

Simulates a crates.io tarball install (no `.git/`):

```bash
mv .git .git.disabled
cargo build --release --workspace
target/release/dreamd --version    # must contain "unknown", must NOT contain "VERGEN_"
target/release/dreamd version      # must NOT contain "VERGEN_"
mv .git.disabled .git
```

Catches regressions where vergen git metadata leaks into release binaries.

---

## DCO sign-off

**Runs on:** `ubuntu-latest`  
**Blocks merge:** Yes (pull requests only)

Every commit in the PR range must include a line that starts at column 0 and carries a name and an email:

```
Signed-off-by: Your Name <you@example.com>
```

```bash
# Sign the last N commits
git rebase --signoff HEAD~N
git push --force-with-lease
```

Or sign at commit time: `git commit -s -m "…"`

---

## MCP shim

**Runs on:** `ubuntu-latest`  
**Blocks merge:** Yes

```bash
cd packages/dreamd-mcp
node --test
```

Version ↔ manifest ↔ `server.json` consistency, arg routing, and redirect/tar safety for the `npx` shim. No Rust required; CI uses Node 20. `manifest.test.js` rejects `PENDING_*` sha placeholders, so this job is red on any commit that carries a version bump whose manifest has not been filled yet (see [`RELEASING.md`](../RELEASING.md)).

---

## Install funnel

**Runs on:** `ubuntu-latest`  
**Blocks merge:** Yes

```bash
cargo build -p dreamd
timeout 180 bash scripts/alpha/install-funnel-suite.sh
```

Cold `setup`, floating npx pin, `doctor` on the scaffold, idempotent re-run, `update --dry-run`, and the AILAB-548 MCP-conflict taxonomy. Starts no daemon.

---

## Upgrade and forget, end to end

**Runs on:** `ubuntu-latest`  
**Blocks merge:** once it is a required check in the branch rules; it is in `notify-failure`

```bash
cargo build --release -p dreamd
# The release in UPGRADE_FROM (ci.yml), downloaded and checked against checksums.txt
bash scripts/upgrade/upgrade-smoke.sh "$RUNNER_TEMP/old/dreamd" target/release/dreamd
bash scripts/forget/forget-e2e.sh target/release/dreamd
bash scripts/trust/trust-e2e.sh target/release/dreamd
```

`upgrade-smoke.sh`: the old release runs `setup` (project files), records events over MCP stdio, dreams and commits. The new binary then reads that store (`doctor`, `recall`, `doctor --provenance`), runs `setup` at the user scope and must leave the project files and every other byte of `~/.claude.json` as they were, appends and dreams on top, and forgets an old event with a receipt `verify` accepts. From 1.6.0 it also checks that the old events read `legacy` (or, from a release that already labels, keep their label), that `doctor --trust` passes, and that the daemon mints the project token for the old store, refuses a request without it (`403`) and answers one with it. Move `UPGRADE_FROM` to each new release.

`forget-e2e.sh`: events, two dream cycles (one through `dreamd watch`), a memory branch, then `forget` of a lesson's exemplar. It checks the receipt, that no file under `.agent/` outside the ledger and no recall result holds the id, then runs the printed `git filter-repo` command and checks that no commit, commit message or object left after a prune holds the id, while the other events stay in history.

`trust-e2e.sh`: one registered client, signed appends sent as parallel MCP tool calls and unsigned ones from a plain `dreamd mcp`, in three clusters. It checks the label of every append (none `replayed`), the `trust` object's observers and `relayed`, the opt-in review (one lesson promoted, two held, `withheld` on recall, a signed release that commits, a final reject, and a later cycle that keeps both), `min_trust` on the CLI, over MCP and over HTTP, `doctor --trust`, an audit bundle that `verify --bundle` accepts, and the project token through `dreamd watch`.

The [air-gapped workflow](../.github/workflows/airgap.yml) also runs on every pull request that changes `crates/`, `Cargo.toml` or `Cargo.lock`.

---

## Binary size reporting

Three jobs report a size to the step summary and compare it to nothing. None is in `notify-failure`.

| Job | Runs on | Build | Notes |
|---|---|---|---|
| `size-report-vectors` | `ubuntu-latest` | `cargo build --release -p dreamd --bin dreamd --features vectors`, stripped | Own cache key, so the feature build never lands in the default NFR-2 measurement |
| `size-report-macos` | `macos-latest` | `cargo build --release`, stripped | |
| `size-report-windows` | `windows-latest` | `cargo build --release`, **unstripped** `dreamd.exe` | `continue-on-error: true` |

The CI NFR-2 gate (stripped `dreamd` ≤ 24 MB) measures the default Linux build only; the `linux-compat` job checks the musl release build against the same limit. The `vectors` feature is off by default and is not a release asset; its size is recorded, never gated. The Windows figure is never a gate. (The release workflow separately enforces the same 24 MB limit on its Linux and macOS release binaries.)

---

## Alpha suite

**Runs on:** `ubuntu-latest`  
**Blocks merge:** No (`continue-on-error: true`; not in `notify-failure`)

```bash
cargo build -p dreamd
timeout 180 bash scripts/alpha/alpha-suite.sh
```

Drives the real MCP stdio protocol in a sandboxed `HOME` with a real daemon: a learning appended as one harness must be recalled by an independent process, on both the daemon path and the JSONL-replay path. See [`scripts/alpha/README.md`](../scripts/alpha/README.md).

---

## Test coverage

**Runs on:** `ubuntu-latest`  
**Blocks merge:** No (report-only)

```bash
cargo install cargo-llvm-cov
rustup component add llvm-tools-preview
scripts/coverage.sh
```

Open `target/coverage/html/index.html` locally. CI uploads the HTML + `lcov.info` as a 14-day artifact named `coverage-report`.

| Threshold | Behavior |
|---|---|
| < 90% line coverage | Soft warning in job summary |
| < 85% line coverage | Stronger warning; does not fail (yet) |

To promote 85% to a blocking gate, uncomment `exit 1` in the workflow's "Summarize + threshold warnings" step.

---

## Notify on main CI failure

Posts to Slack when a **push to `main`** fails any of: lint, test, size-gate, tarball-sentinel, idle-rss-gate, linux-compat, audit, deny. Requires the `SLACK_WEBHOOK_URL` secret; without it the step logs a notice and passes. Does not run on PRs.

---

## Release workflow (tags only)

Triggered by pushing a tag matching `v[0-9]+.[0-9]+.[0-9]+*`. Not a PR gate for ordinary contributor PRs, and it does **not** run the test suite — a tag is only as green as the `main` commit it points at.

1. **Build** — `cargo build --release --target <triple>` (default features) for four targets, each packaged as `<asset>.tar.gz` holding the binary at its root:

   | Target | Asset | Notes |
   |---|---|---|
   | `x86_64-unknown-linux-musl` | `linux-x86_64` + `linux-x86_64-musl` | static; one binary under two names, consumed by the `dreamd-mcp` shim as `linux-x86_64`. Checked by `scripts/linux-compat.sh` before it is packaged. There is no glibc Linux asset (BZR-1438). |
   | `x86_64-apple-darwin` | `darwin-x86_64` | consumed by the shim |
   | `aarch64-apple-darwin` | `darwin-aarch64` | consumed by the shim |
   | `x86_64-pc-windows-msvc` | `windows-x86_64` | `continue-on-error`; not stripped, no size check, no manifest entry |

   Linux and macOS binaries are stripped and fail the build above 24 MB (25,165,824 bytes, NFR-2).
2. **Release** — regenerates `packages/dreamd-mcp/manifest.json` from those exact binaries with `scripts/update-mcp-manifest.sh` (sha256 of the *extracted* `dreamd`, three shim platforms), writes `checksums.txt`, signs SLSA build provenance for each tarball (`actions/attest-build-provenance`; check one with `gh attestation verify <file> --repo botzrDev/dreamd`), pulls the `## [X.Y.Z]` block out of `CHANGELOG.md` as the release notes, and creates a **draft** GitHub Release with the tarballs, `checksums.txt`, and `manifest.json` attached. A tag whose name contains a hyphen (`v0.1.0-rc.5`) is marked a prerelease; a hyphen-free tag (`v1.0.0`) is a stable release once the draft is published.
3. **Manifest PR** — the same job pushes a `chore/mcp-manifest-vX.Y.Z` branch with the regenerated manifest (a DCO-signed bot commit) and opens a PR to `main`. It never pushes to `main`.

Nothing here publishes to npm or the MCP Registry, and nothing takes the release out of draft. Those are human steps; the full procedure is [`RELEASING.md`](../RELEASING.md).

See [`.github/workflows/release.yml`](../.github/workflows/release.yml).

---

## Nightly workflow

Daily at 06:00 UTC (and on manual dispatch), on `ubuntu-latest`. One job runs three property-test suites at `PROPTEST_CASES=1024`, kept out of PR CI to keep the merge cycle short:

```bash
PROPTEST_CASES=1024 cargo test -p dreamd-core --test episodic_scan_proptest
PROPTEST_CASES=1024 cargo test -p dreamd-core --test salience_proptest
PROPTEST_CASES=1024 cargo test -p dreamd-protocol --test roundtrip_proptest
```

Nightly does not run the size gate, lint, or the full suite, so a green nightly says nothing about those.

---

## MCP manifest workflow

Manual dispatch only, with a `version` input (semver, no leading `v`). A pre-release helper: it builds the three shim targets (`linux-x86_64`, `darwin-x86_64`, `darwin-aarch64`), runs `scripts/update-mcp-manifest.sh`, and uploads the resulting `manifest.json` as the `mcp-manifest` artifact. It commits nothing and opens no PR. The normal release path does not need it — `release.yml` produces the manifest that ships.

---

## Publish workflow

Manual dispatch only (Actions > Publish > Run workflow), with `tag` (e.g. `v1.4.1`), `npm_ref` (the head of `chore/mcp-manifest-<tag>`, which holds the filled manifest) and `targets`. It publishes `dreamd-mcp` to npm and `server.json` to the MCP Registry from `npm_ref`, and the three crates to crates.io from the tag, all with trusted publishing (GitHub OIDC), so no registry token is stored here. Each job first checks that its version matches the tag. npm and crates.io each need a one-time trusted-publisher entry naming `botzrDev/dreamd` and `publish.yml`; the steps are in the workflow's header comment. The npm job also moves the `next` dist-tag to the new version, and skips the publish when npm already holds it, so a rerun is safe.

---

## Install check workflow

Manual dispatch only (Actions > Install check > Run workflow), with `version` (e.g. `1.4.2`, no leading `v`). Run it after the Publish workflow. In each of `node:22-bookworm`, `node:22-alpine`, `ubuntu:22.04` and `debian:12` it runs the published package at that version with `npx --yes`: `version`, which must print `dreamd <version>`, then `setup --yes --harness claude` in an empty project, which must create `.agent/`. The two images without Node get the runner's Node 22 mounted read-only. It downloads only from npm and the GitHub Release, so it checks what users get, not a local build. This is the container check in RELEASING.md step 7.

## CodeQL workflow

Static analysis of the Rust workspace (`rust`), the Node shim (`javascript-typescript`) and the workflow files (`actions`), one matrix job per language, all with `build-mode: none`. Results show under the repository's Security tab → Code scanning. It is not a required check.

---

## Scorecard workflow

Runs the [OpenSSF Scorecard](https://github.com/ossf/scorecard) and publishes the result to the public Scorecard API (the source for a README badge) and to code scanning. The publish API rejects a workflow that adds steps, top-level write permissions, or workflow-level `env`/`defaults`, so keep the job as it is.

---

## Quick local pre-push checklist

Run these before opening a PR to catch most CI failures in one pass:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features --workspace
cargo build --release -p dreamd && strip target/release/dreamd
```

`--all-features` compiles `vectors` and `mcp-http`. The `vectors` build downloads a prebuilt ONNX Runtime, so a cold cache needs network. Offline, drop `--all-features` (default features only; that is not the CI lint or test job):

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Optional deeper checks:

```bash
cargo audit
cargo deny check
scripts/idle-rss.sh
scripts/coverage.sh
```

---

## See also

- [../CONTRIBUTING.md](../CONTRIBUTING.md) — DCO, commit conventions, dev setup
- [../RELEASING.md](../RELEASING.md) — release procedure around `release.yml`
- [../PERF.md](../PERF.md) — last recorded size / RSS / latency numbers
- [../deny.toml](../deny.toml) — license and advisory policy
- [README.md](./README.md) — documentation index

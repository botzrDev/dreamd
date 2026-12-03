# Self-hosted and air-gapped install

This page installs dreamd on a host with no outbound network: an on-premises
server, a lab machine, or a site that keeps its data in its own building. You
fetch and check the files on a connected machine, carry them across, and
install them on the offline host. Nothing on the offline host reaches the
internet, and the agent that uses dreamd can run on any model, because dreamd
only stores and ranks what the agent writes.

The steps are for the 1.4.6 release. Replace `v1.4.6` with the tag you install.
The same steps work for 1.5.0 and later; see [Upgrade an offline host](#upgrade-an-offline-host)
for what changes in 1.5.0.

## What was tested

The CI workflow [`airgap.yml`](../.github/workflows/airgap.yml) runs this
page on Linux x86_64 inside a network namespace with no route out
(`unshare --net`), where any outbound connection fails at once:

- **Release binary.** The connected side downloads the release, checks the
  checksum and fetches the Sigstore trusted root. With no network, it checks
  the signed build provenance with `gh attestation verify --custom-trusted-root`,
  installs the binary, and runs [`scripts/airgap/offline-smoke.sh`](../scripts/airgap/offline-smoke.sh).
- **Source build.** The connected side runs `cargo vendor`. With no network,
  `cargo build --release --offline --locked` builds dreamd and the same smoke
  test runs on that binary.

The smoke test runs the whole record loop: `init`, an MCP stdio session
(`initialize`, `tools/list`, three `append_node` calls, `search_nodes`),
`dreamd watch` on its socket, a dream cycle through the daemon, `recall`,
`doctor --provenance`, `proof`, `forget --proof`, and `verify` with the owner's
key pinned. On a build that has `dreamd audit export` it also writes and
verifies an audit bundle. The release binary passed it with v1.4.6.

Not tested: macOS and Windows offline (the steps are the same, but CI cuts
the network only on Linux), a real IDE harness reading the MCP config below
(the test speaks MCP over stdio to `dreamd mcp` directly), and the
`dreamd service` unit on an offline host.

## What dreamd sends over the network

The `dreamd` binary makes one kind of outbound call, and only when you opt in:

| What | When | Offline |
|---|---|---|
| The LLM dream cycle | An `ANTHROPIC_API_KEY` or `OPENAI_API_KEY` (or a key in `secrets.toml`) is found for the configured model | Leave keys unset, or set `cost_cap_usd = 0`. See [The dream cycle offline](#the-dream-cycle-offline) |
| The `dreamd-mcp` npm shim | `npx -y dreamd-mcp` downloads the binary from GitHub releases and npx reaches the npm registry | Do not use the shim offline. Run the binary directly |

There is no telemetry and no update check. `dreamd update` and
`dreamd uninstall` only stop local processes and clear local caches. Recall is
BM25 × salience over a local index, with no embedding model to download. The
`vectors` command needs a source build with the `vectors` feature and
downloads a model; the release binary has it off and the command exits 2.

## What the offline host needs

- Linux x86_64 (the binary is static, so any distribution, glibc or musl) or
  macOS on Intel or Apple silicon. Windows is covered in [windows.md](./windows.md);
  its offline install is not tested.
- `git`. `dreamd init` needs a project root (a folder with `.git/`,
  `Cargo.toml`, `package.json` or `pyproject.toml`), and each dream cycle
  commits the memory files to the project's git repository.
- Nothing else: no Node, no npm, no Rust (unless you build from source), no
  container runtime.

## 1. On the connected machine: fetch and check

Download the tarball for the offline host's platform, the checksums and the
signed provenance bundle from the
[release page](https://github.com/botzrDev/dreamd/releases), or with `gh`:

```bash
TAG=v1.4.6
gh release download "$TAG" -R botzrDev/dreamd \
  -p linux-x86_64.tar.gz -p checksums.txt -p "dreamd-$TAG-provenance.sigstore.json"
```

The tarballs are `linux-x86_64.tar.gz`, `darwin-x86_64.tar.gz` and
`darwin-aarch64.tar.gz`. Each holds one file, `dreamd`.

Check the checksum. `checksums.txt` names each file by its path in the build
(`dist/<name>/<name>`), so compare the hash by hand:

```bash
grep ' dist/linux-x86_64.tar.gz/linux-x86_64.tar.gz$' checksums.txt
sha256sum linux-x86_64.tar.gz      # macOS: shasum -a 256 linux-x86_64.tar.gz
```

The two hashes must match. For v1.4.6, `linux-x86_64.tar.gz` is
`430ddbb53f44d80a97ccd72f5e34e163b533c6d23500cdee0c2799566b023f14`.

Check the signed build provenance, which shows the tarball was built by this
repository's release workflow from the tagged commit:

```bash
gh attestation verify linux-x86_64.tar.gz --repo botzrDev/dreamd \
  --bundle "dreamd-$TAG-provenance.sigstore.json"
```

To check it again on the offline side, also save the Sigstore trusted root:

```bash
gh attestation trusted-root > trusted_root.jsonl
```

## 2. Carry the files across

Copy these to the offline host on whatever medium your site allows:

- the tarball (`linux-x86_64.tar.gz` or a darwin one)
- `checksums.txt`
- optional, for the offline signature check: `dreamd-<tag>-provenance.sigstore.json`
  and `trusted_root.jsonl`

On the offline host, compare the checksum again as in step 1. If the host has
the `gh` CLI, it can check the signature with no network:

```bash
gh attestation verify linux-x86_64.tar.gz --repo botzrDev/dreamd \
  --bundle dreamd-v1.4.6-provenance.sigstore.json \
  --custom-trusted-root trusted_root.jsonl
```

## 3. Install the binary

```bash
tar -xzf linux-x86_64.tar.gz
sudo install -m 0755 dreamd /usr/local/bin/dreamd   # or: install -m 0755 dreamd ~/.local/bin/dreamd
dreamd --version
```

`dreamd --version` prints one line, for example
`dreamd 1.4.6 (64e7072 build:2026-11-30 target:x86_64-unknown-linux-musl schema:1.0 vectors:off)`.
The binary is installed system-wide, but everything it writes is per user
(`~/.agent/`) and per project (`<project>/.agent/`). Run it as the user who
runs the agents, never as root.

## 4. Set up a project

```bash
cd ~/your-project        # a git repository; run `git init` first in a new folder
dreamd init
```

`init` creates `.agent/`, adds `.agent/.dreamd/` to `.gitignore`, and registers
the project in `~/.agent/registry.toml`.

Use `dreamd init`, not `dreamd setup`, to wire the agent: `setup` writes an MCP
config that runs `npx -y dreamd-mcp`, and npx needs the npm registry. Write the
config by hand instead (next step).

## 5. Point the agent harness at the binary

Claude Code reads `.mcp.json` at the project root:

```json
{
  "mcpServers": {
    "dreamd": {
      "command": "/usr/local/bin/dreamd",
      "args": ["mcp"]
    }
  }
}
```

Cursor reads the same shape from `.cursor/mcp.json` in the project. In a global
config such as `~/.cursor/mcp.json`, the harness may start the server outside
the project, so name the project:

```json
{
  "mcpServers": {
    "dreamd": {
      "command": "/usr/local/bin/dreamd",
      "args": ["mcp", "--project-root", "/home/you/your-project"]
    }
  }
}
```

Any MCP-aware harness works the same way: the command is the binary and the
argument is `mcp`. It serves the two tools `search_nodes` and `append_node`
over stdio. Other harnesses: [adapters.md](./adapters.md).

A later `dreamd setup --scope project` leaves this entry alone, because it does
not run `npx -y dreamd-mcp`; only `setup --force` would replace it. A plain
`dreamd setup` (`--scope user`, the default since 1.5.0) would add an
`npx -y dreamd-mcp` entry to `~/.claude.json` and `~/.cursor/mcp.json`, which
an offline machine cannot run, so do not run it there.

## 6. Optional: one daemon for several agents

With several agents on one machine sharing a project, run one long-lived
writer:

```bash
cd ~/your-project
dreamd watch            # foreground; binds ~/.agent/dreamd.sock, mode 0600
```

or install it as a per-user service (`dreamd service install`, systemd
`--user` on Linux, a LaunchAgent on macOS). See [install.md](./install.md).
`dreamd mcp` bridges to a running daemon and works in-process without one.

## The dream cycle offline

`dreamd dream` turns recurring events into lessons in `.agent/semantic/LESSONS.md`.
With no API key it writes a deterministic lesson (a copy of the cluster's
representative event, citing it) and makes no network call. That is the mode
for an air-gapped host. Two ways to keep it there:

- Leave `ANTHROPIC_API_KEY` and `OPENAI_API_KEY` unset, and keep no
  `secrets.toml`. `dreamd dream --no-llm` also forces the deterministic lesson
  for one run.
- Set the spend cap to zero in `~/.config/dreamd/config.toml`, which means
  "never call a model" even when a key is present:

  ```toml
  cost_cap_usd = 0
  ```

If a key is set by mistake on a host with no network, the cycle tries the
model three times, fails to connect, logs a warning, and writes the
deterministic lesson. It does not fail the cycle. Both behaviors were checked
with v1.4.5 under `unshare --net`, and the model client is unchanged in
1.4.6.

**Self-hosted models: not supported in 1.4.6.** `provider = "openai"` with
`endpoint = "http://<host>/v1/"` sends the request to an OpenAI-compatible
server on your network, but the cycle calls a model only when it knows the
model's price, and 1.4.6 knows two: `claude-haiku-4-5` and `gpt-4o-mini`. Any
other model name is treated as over the cap and gets the deterministic lesson,
with the warning `no published rate for this model`. The model client
also follows `HTTP_PROXY`, `HTTPS_PROXY` and `NO_PROXY`, so when the
environment names a proxy, add an internal model host to `NO_PROXY`. Support for a local model under its own name is
a plan, not a shipped feature.

## Check the record offline

Every check below reads local files and needs no network:

```bash
dreamd doctor --provenance                      # recompute the ledger root, compare it with the signed stored roots
dreamd proof <evt_id> --out proof.json          # membership proof under a signed stored root
dreamd forget <evt_id> --proof receipt.json     # remove one event and write a signed forget receipt
dreamd verify --store . --key <public key hex> proof.json receipt.json
```

The public key is in `~/.agent/provenance_key.json` (created by the first dream
cycle or forget). Pin it with `--key` so a signature by any other key is a
fault. A signature shows who wrote a record, not that it is true, and a forget
receipt records the removal from the store, not that every copy is gone: git
history, clones, backups and the agent's own transcripts can keep a copy. See
[provenance.md](./provenance.md).

`dreamd audit export --out <dir>` writes one folder to hand an auditor, checked
with `dreamd verify --bundle <dir>`. It is new in 1.4.6.

## Upgrade an offline host

1. Stage and check the new release on the connected machine (step 1), and
   carry it across (step 2).
2. Stop every `dreamd watch` and `dreamd mcp` of the old version: close the
   harness sessions, stop a foreground `watch`, or `systemctl --user stop dreamd.service`.
   A client and a daemon of different versions refuse each other with
   `version mismatch`.
3. Replace the binary at the same path (`sudo install -m 0755 dreamd /usr/local/bin/dreamd`).
4. Start the daemon again (`dreamd watch` or `dreamd service restart`) and
   reload the harness.

The store format did not change between 1.4.1 and 1.4.6, so no migration is
needed. From 1.5.0, a plain `dreamd setup` writes the per-user configs that run
`npx -y dreamd-mcp`, so keep the hand-written configs from step 5 on an
offline host. Read the [CHANGELOG](../CHANGELOG.md) section of each version you skip.

## Build from source offline

For a site that builds everything itself:

1. On the connected machine, clone the repository at the tag and vendor every
   dependency:

   ```bash
   git clone --branch v1.4.6 https://github.com/botzrDev/dreamd && cd dreamd
   mkdir -p .cargo
   cargo vendor --locked vendor > .cargo/config.toml
   ```

   `cargo vendor` prints the `[source]` config that points cargo at `vendor/`;
   the redirect writes it to `.cargo/config.toml`.
2. Carry the whole folder across, `vendor/` and `.cargo/` included.
3. Install the Rust toolchain on the offline host from a standalone installer
   ([forge.rust-lang.org/infra/other-installation-methods.html](https://forge.rust-lang.org/infra/other-installation-methods.html)).
   `rust-toolchain.toml` pins 1.95.0; with rustup, a missing toolchain is a
   download, so install that version first or build with
   `RUSTUP_TOOLCHAIN=<installed>`.
4. Build with no network:

   ```bash
   cargo build --release --offline --locked -p dreamd
   install -m 0755 target/release/dreamd /usr/local/bin/dreamd
   ```

The default features build offline. The `vectors` feature downloads its model
at run time, and `--all-features` pulls in a library whose build script
downloads a prebuilt; neither is tested offline.

## Rehearse it

To run the same test as CI on your own Linux host, with the network cut by a
network namespace. Root only opens the namespace; the test runs as you, in a
temporary `HOME`, so it does not touch your own `~/.agent/`:

```bash
sudo unshare --net -- sudo -u "$(id -un)" -- bash scripts/airgap/offline-smoke.sh /usr/local/bin/dreamd
```

It refuses to start if the namespace has any interface but loopback or any
route, and prints `PASS: ...` when every step passed.

## See also

- [install.md](./install.md): the per-user service
- [configuration.md](./configuration.md): `config.toml`, `secrets.toml` and the LLM keys
- [provenance.md](./provenance.md): the ledger, stored roots, receipts and proofs
- [../SECURITY.md](../SECURITY.md): the threat model

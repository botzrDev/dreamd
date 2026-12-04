# Security policy

## Reporting a vulnerability

**Do not open a public GitHub issue for security vulnerabilities.**

Report it privately in either of these ways:

- Open a private advisory: [Report a vulnerability](https://github.com/botzrDev/dreamd/security/advisories/new) (Security tab → Report a vulnerability). Only the maintainers can see it.
- Email `austin@botzr.com` with the subject line `dreamd security: <short description>`.

Please include:

- A description of the issue and its impact.
- Steps to reproduce, or a proof-of-concept.
- The version, OS, and any relevant configuration (custom socket paths, etc.).
- Whether you are willing to be credited.

You should receive an acknowledgement within 5 business days. We aim to provide an initial assessment within 10 business days and a fix or mitigation timeline within 30 days, depending on severity.

We follow a coordinated-disclosure model: please give us a reasonable window to ship a fix before publicly disclosing.

## Supported versions

Security fixes land on `main` and the latest release.

| Version | Supported |
|---|---|
| `1.5.x` | Yes |
| `main` | Yes |
| Anything else | No |

`1.5.x` is the current release line. Fixes land on `main` and the latest release.

## Verifying a release

Release tarballs built by `release.yml` carry signed SLSA build provenance that names
the repository, workflow, commit and tag that built them. Releases before the first
one with provenance have only `checksums.txt`. To check a download:

```sh
gh attestation verify linux-x86_64.tar.gz --repo botzrDev/dreamd
```

`checksums.txt` on each release lists the SHA-256 of every asset.

## Threat model (summary)

The reference implementation is local-first and single-tenant. It assumes:

- The host machine and the user account running `dreamd` are trusted.
- Other local users on the same machine are **not** trusted.
- The network is **not** trusted by default.

The daemon enforces:

- **Unix:** binds to a Unix domain socket at `~/.agent/dreamd.sock` with `0600` permissions. Every request is authenticated by validating the connecting peer's UID via `SO_PEERCRED` (Linux) or `getpeereid` (macOS); requests from any other UID are rejected. The daemon log `~/.agent/dreamd.log` (or `<socket>.log` for a daemon on another `DREAMD_SOCK`) is mode `0600`. `dreamd watch` appends to it after it binds the socket, and renames it to `dreamd.log.1` at a start once it reaches 8 MiB.

- **`personal/` LLM exclusion.** `.agent/personal/` is never included in the dream-cycle composition prompt unless the operator passes `dreamd dream --share-personal` (or sends `x-dreamd-share-personal: 1` to `POST /api/v1/dream`). Consent is **per call**: there is no config key, no environment variable, and no sticky state — a cycle that was not asked, on that invocation, to share the personal layer does not read it. See [Personal-layer consent](#personal-layer-consent) below.
- **LLM cost cap** ($0.10/cycle by default, `cost_cap_usd`) enforced *before* the request, with deterministic fallback.

**Shipped in v0.1.1:**

- **Windows:** `127.0.0.1` on an ephemeral port with bearer token in `~/.agent/auth.json`. The token is 32 random bytes minted by `dreamd service install` (rotated by `install --force`) and the file is ACL-restricted to the installing user; `dreamd watch` only reads it, re-reads it on every request, and answers `401` to a missing or wrong token.

**Shipped in v1.0.0 (AILAB-197, AILAB-206):**

- **TCP binding to non-localhost** is refused unless `dreamd watch --insecure` is passed (test environments only). `--bind <IP[:port]>` picks the TCP address; a non-loopback one without `--insecure` is refused before anything binds, and every start with `--insecure` logs a warning. Unix `dreamd watch` still has no TCP listener: `watch --bind` / `watch --insecure` exit 2 there. `--insecure` does not skip the bearer token or the `auth.json` requirement, and `~/.agent/server.json` still names a loopback host, so local clients (`dreamd status`, MCP) only ever dial loopback.
- **`dreamd mcp --bind` (AILAB-206)** is the one TCP listener on Unix. It is compiled only into builds with the non-default `mcp-http` cargo feature, so prebuilt release binaries have no TCP listener on Unix at all. It serves opt-in Streamable HTTP MCP at `/mcp`, loopback by default through the same bind gate (non-loopback needs `--insecure`). It has **no bearer token** and no `auth.json` — any local process can reach a loopback bind, which is weaker than stdio or the `0600` + `SO_PEERCRED` socket — and it does not write `server.json`. Default `dreamd mcp` stays stdio. See [docs/mcp-transports.md](docs/mcp-transports.md).

### Same-user-cross-project surface

Routing uses the `X-Agent-Root` header (project root path). Peer-credential auth (Unix) and the bearer token (Windows) verify **same user**, not same project. Since DMD-131, every request that names a project must also carry that project's token in `X-Dreamd-Project-Token`. A request for a registered project without its token, or with another project's token, is refused with `403` before any handler runs, and the refusal names the token file, never a token.

**Design decision (DMD-131): per-project tokens, not per-project sockets.**

- Tokens work the same on both transports. Unix keeps one `0600` socket with the peer-UID check, and Windows keeps its loopback port with the bearer token; the project token is checked inside either. Per-project sockets would need one listener per project on Unix, would run into the socket path length limit for deep project paths, and have no counterpart on the Windows TCP transport.
- **Where the token lives.** `<project>/.agent/.dreamd/project_token`: 32 random bytes from the OS, as 64 hex characters, `0600` on Unix. `.agent/.dreamd/` is gitignored by `dreamd init`, so the token is not committed with the memory. The file is the only record: the daemon reads it on every request, and it is not copied into `~/.agent/registry.toml`.
- **How harness configs get it.** They do not. No token goes in `.mcp.json`, `~/.claude.json` or any other harness config. `dreamd mcp` finds its project as before, then reads that project's token from the store before each call to the daemon. The `dreamd dream` proxy does the same. A curl or script caller reads the file (see [docs/http-api.md](docs/http-api.md#project-tokens)).
- **Who mints it.** `dreamd init` writes it for a new store. A store with no token (made by an earlier version, or after `git clean -fdX`) gets one from the daemon on its first request, which is refused. Minting writes into that project's own store, so it hands nothing to the caller that asked. dreamd's own clients never write the token: after that refusal they read the new file and send the call once more.
- **Rotation.** Delete the file; the next request writes a new one and the old token stops working at once.

**What this covers.** A caller reaches a project's memory through the daemon only if it can read that project's store. An agent confined to its own project folder, for example by a harness filesystem sandbox, can recall and append only its own project's memory, even though the daemon socket serves every project of the user.

**What this does not cover.** A process that runs as the user without such a limit can read every project's token, and every project's memory files directly, so the token adds nothing against it. Whether a path is registered is still visible: an unregistered path is `404` before the token is checked. Cross-repo governance (one caller allowed into several projects by policy) is not built; it stays deferred.

## Lesson-injection surface

`LESSONS.md` and `PREFERENCES.md` are plain files on disk. Any process running as the user can write to them and influence agent recall — the standard agent-memory threat model, not a dreamd-specific bypass.

- dreamd does not filter "malicious" lesson content (unsolved problem; false confidence).
- Users should treat `.agent/` like shell rc files: review with `git diff` if the repo is committed.
- The redaction scrubber (below) targets **secret leakage**, not prompt injection.
- The structural answer is a trust label on every fragment, joined on derivation and read by whatever releases an effect, so a lesson from an untrusted source cannot cause a privileged action. That is direction (`ROADMAP.md`, "Direction — provenance and trust"), a design that needs its own spec. Nothing in dreamd implements it today.

## Privacy and redaction

**The `dreamd` binary makes network calls only during the dream cycle, and only when an API key is present.** LLM-assisted composition shipped in v0.1.1: when there is a key for the vendor the configured model goes to — `ANTHROPIC_API_KEY` or `anthropic_api_key` for Anthropic, `OPENAI_API_KEY` or `openai_api_key` for OpenAI, from the environment or from `secrets.toml` in the platform config directory (`~/.config/dreamd/secrets.toml` on Linux; mode must be exactly `0600` or the file is ignored) — `dreamd dream` and `POST /api/v1/dream` send the promoted cluster's `AGENT_LEARNINGS.jsonl` event bodies to the configured model to compose the `LESSONS.md` body. Each key is sent only to its own vendor. With no usable key for that vendor — or with `--no-llm` — nothing leaves the device and the cycle writes the deterministic exemplar copy instead. Recall, append, indexing, and every other command make no network calls at all.

Two things outside that sentence do use the network. The `npx -y dreamd-mcp` shim downloads the prebuilt binary from this repository's GitHub releases and verifies its SHA-256 before running it. And a binary you build yourself with the non-default `vectors` cargo feature downloads an embedding model when you run `dreamd vectors enable`; the prebuilt binaries are built without that feature, and the command exits 2 on them without touching the network.

### Personal-layer consent

`.agent/personal/` is excluded from that request **by default and by construction**. The composition prompt is built from the promoted cluster alone; the function that builds it is never handed the store, so it cannot reach `personal/` whatever the operator has put there.

Passing `dreamd dream --share-personal` — or sending `x-dreamd-share-personal: 1` — appends `personal/` to that one prompt:

- **Per call, never sticky.** The flag authorizes exactly the cycle it is passed to. There is no config key and no persisted consent.
- **Only `personal/`.** Regular UTF-8 files directly under `.agent/personal/`, ordered `PREFERENCES.md`, `DECISIONS.md`, then the rest by name. Subdirectories are not walked, and a symlink whose target resolves outside `personal/` is refused rather than followed.
- **16 KiB cap**, the same ceiling `GET /api/v1/preferences` truncates at. Over-cap content is truncated with a `WARN`.
- **Logged every time.** A cycle that attaches personal bytes emits a `WARN` naming `share-personal` and `personal/`, so a disclosure is visible in the daemon log rather than silent.
- **Nothing is persisted.** Personal bytes are prompt context only. The dream cycle still never distills `personal/` into `semantic/`, and the citation trailer still names only `evt_` ids from the episodic log.
- **`--no-llm` wins.** `--no-llm --share-personal` is legal and discloses nothing: with no request, there is nobody to consent to. `personal/` is not even read.

`GET /api/v1/preferences` is unaffected — it serves `PREFERENCES.md` to the local agent over the UDS and is not an LLM call.

On every append — `POST /api/v1/learn` and MCP `append_node` alike — a pattern scrubber runs over `content` **before persistence** (on by default; disable with `redaction = false` in config). It replaces the secret shapes listed in [configuration.md](docs/configuration.md#redaction) with `[REDACTED]` — logging `redaction_hits` but not rejecting the request. `dreamd doctor` lists the stored records that match, by line and event id. It is a fixed pattern list, not a guarantee: a secret in any other shape is stored as written.

Redaction applies to what is stored, not to logs. With `DREAMD_LOG=debug` or `trace`, the MCP server's library logs each request in full, before redaction, so an `append_node` that holds a secret puts it on `dreamd mcp`'s stderr, which your harness may keep in its MCP log. Keep `DREAMD_LOG` at its default when a session may handle secrets. `dreamd forget` does not read that stderr. It does read the daemon log for the forgotten id and reports the lines that hold it, without editing the log ([provenance.md](docs/provenance.md#the-daemon-log)). At `debug` or `trace` the daemon log can also hold content, which forget does not look for.

## Untrusted-input caps

- **`PREFERENCES.md`:** 16 KB read cap; responses may include `X-Dreamd-Truncated: true` and `X-Dreamd-Original-Size`.
- Caps address DoS and token cost, not injection.

## Environment variables

The MCP shim, the clients and `dreamd watch` honor two overrides. Both assume a trusted local environment; a process that can set environment variables for your user can redirect dreamd traffic.

| Variable | Effect | Risk |
|---|---|---|
| `DREAMD_SOCK` | Overrides the Unix socket path (default `~/.agent/dreamd.sock`). Clients connect to it, and `dreamd watch` binds it, including a path outside `~/.agent`. The socket is still created `0600`, and the peer-UID check is unchanged. Must be absolute; `dreamd watch` exits 1 on a relative value. | On a client: redirects MCP and CLI traffic to an attacker-controlled socket that impersonates the daemon API. On the daemon: a process that can set the daemon's environment (a shell profile, a service manager's environment) chooses where it binds. |
| `DREAMD_BIN` | Skips hash verification and runs the specified binary instead of the shim-downloaded release artifact. Refused unless `DREAMD_BIN_ALLOW_UNVERIFIED=1` is also set to confirm the bypass. | Runs arbitrary code with the privileges of the MCP server process. Intended for local development only. |

Do not set these in shared shells, CI secrets, or harness configs you did not author. The reference implementation does not read them from project config files.

## Out of scope

Issues we do **not** consider security vulnerabilities:

- Denial-of-service from a local user with the same UID as the daemon (they can already do anything the daemon can).
- Any issue requiring the `dreamd watch --insecure` test mode (a non-loopback bind) on a trusted network.
- Bugs in third-party AI agents or MCP clients that consume the API.

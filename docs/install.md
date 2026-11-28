# Installing dreamd as a per-user service

`dreamd service install` registers `dreamd watch` with your login session's
service manager — a systemd `--user` unit on Linux, a LaunchAgent on macOS, a
logon-triggered scheduled task on Windows — so the daemon starts at login and
is restarted if it dies. `dreamd service start` starts it on demand; `dreamd
service restart` bounces it; `dreamd service status` reports what the service
manager thinks of it; `dreamd service uninstall` removes it again. All five
verbs shell out to `systemctl --user` / `launchctl` / `schtasks` as you; none
needs `sudo` or an elevated prompt, and none should ever be run with one.

This is **optional**. If you run one agent, the in-process MCP server that
`npx -y dreamd-mcp` starts is enough — nothing on this page is required.
Install the service when several agents on one machine share a project and you
want one long-lived `dreamd watch` to be the single writer, instead of leaving
it running in a terminal ([GUIDE.md §5](../GUIDE.md#5-daemon-mode)).

## One daemon per user, not per machine

The daemon binds `~/.agent/dreamd.sock` with mode `0600`, so only your user can
connect. The first process to bind it is the writer: a second `dreamd watch`
finds the live socket and exits 1 instead of taking it over, while a stale socket
file left behind by a crashed daemon is unlinked and rebound. Every request is
then checked against the connecting peer's UID (`SO_PEERCRED` on Linux,
`getpeereid` on macOS) and rejected with `403` if it is not the daemon owner's
— see [../SECURITY.md](../SECURITY.md).

That is why the service is a **user** unit / LaunchAgent and not a system
daemon: it has to run as the same user as the agents that talk to it, and its
socket and log live under that user's home. Never `sudo dreamd service install`.
If you need the daemon under a different account, log in as that account and
run `dreamd watch` there.

## Linux (systemd `--user`)

Run from inside the project you want the daemon to serve:

```bash
cd ~/your-project
dreamd service install
```

This writes `~/.config/systemd/user/dreamd.service` (`Type=simple`,
`ExecStart=<this binary> watch`, `WorkingDirectory=<project root>`,
`Restart=on-failure`, and at most 5 starts in 5 minutes through
`StartLimitIntervalSec=300` and `StartLimitBurst=5`), then runs
`systemctl --user daemon-reload` and `systemctl --user enable --now
dreamd.service`. Re-running it overwrites the unit silently; `--force` is
accepted and ignored on Linux. A unit that keeps failing, such as one whose
binary is gone, stops after the fifth start in `failed` state instead of
restarting forever. `install`, `start` and `restart` each run
`systemctl --user reset-failed dreamd.service` first, so they work on such a
unit right away.

To start it later without reinstalling:

```bash
dreamd service start          # systemctl --user start dreamd.service
```

To bounce a running one — after upgrading the binary in place, for example:

```bash
dreamd service restart        # systemctl --user restart dreamd.service
```

To check on it:

```bash
dreamd service status         # running / stopped / failed / not-installed, PID, start time, last 10 log lines
journalctl --user -u dreamd.service   # optional: the daemon's stderr in the user journal
ls -l ~/.agent/dreamd.sock    # srw------- owned by you
tail -f ~/.agent/dreamd.log
```

When no unit is installed, Linux prints:

```text
service: not-installed
backend: systemd
pid: -
active_since: -
recent log: (none)
```

A running unit fills `pid` and `active_since` and, when the daemon log has lines, prints `recent log (last 10 lines):` with those lines indented. `dreamd status` is a different command (socket liveness); its log tail is 5 lines.

`dreamd status` is the daemon-level view — Unix-socket liveness, the project
under your current directory, when the last dream cycle ran — and works for a
foreground `dreamd watch` too, whereas `dreamd service status` reports what
systemd (or launchd) thinks of the unit; the two can disagree, e.g. a foreground
`watch` live with no unit installed.

Without a systemd user instance (probe: `/run/systemd/system` — most
containers, WSL without systemd, non-systemd distros) all five verbs exit 2
and tell you to run `dreamd watch` in the foreground instead:

```text
dreamd: error — dreamd service requires systemd --user; run `dreamd watch` in the foreground instead.
```

Nothing is written.

## macOS (LaunchAgent)

```bash
cd ~/your-project
dreamd service install
```

This writes `~/Library/LaunchAgents/dev.dreamd.dreamd.plist` — Label
`dev.dreamd.dreamd`, `ProgramArguments` = this binary + `watch`,
`WorkingDirectory` = the project root, `RunAtLoad`, and `KeepAlive` with
`SuccessfulExit=false` (restart on failure, stay down after a clean exit) — and
loads it with `launchctl bootstrap gui/$(id -u) <plist>`.

If the plist already exists, `install` refuses with exit 2 and leaves the
existing file untouched. Pass `--force` to overwrite it:

```bash
dreamd service install --force
```

`--force` **is** the confirmation — there is no interactive prompt, so the
command behaves the same from a script, a non-tty, or `npx`. It rewrites the
plist, runs `launchctl bootout gui/$(id -u)/dev.dreamd.dreamd` (errors ignored
— the agent may not be loaded yet), then `bootstrap`s the new file.

To (re)start the loaded agent:

```bash
dreamd service start          # launchctl kickstart -k gui/$(id -u)/dev.dreamd.dreamd
```

To bounce it:

```bash
dreamd service restart        # launchctl kickstart -k gui/$(id -u)/dev.dreamd.dreamd
```

On macOS that is the **same argv** as `start`: `kickstart -k` already kills the
running instance before relaunching it, so start's command *is* the bounce.
Only the line printed differs (`restarted …`).

To inspect it:

```bash
dreamd service status         # running / stopped / not-installed, PID, last 10 log lines
launchctl print gui/$(id -u)/dev.dreamd.dreamd   # raw launchd view of the agent
tail -f ~/.agent/dreamd.log
ls -l ~/.agent/dreamd.sock
```

Logs are in `~/.agent/dreamd.log`, written by `dreamd watch` itself through its
tracing file layer, not by launchd. The plist deliberately sets no
`StandardOutPath` / `StandardErrorPath` (that would be a second writer on a
file the daemon truncates at start) and no `EnvironmentVariables`.

The `gui/<uid>` domain requires a GUI login session. Over headless SSH — no
desktop session for your user — `bootstrap` and `kickstart` fail; run
`dreamd watch` in the foreground there instead.

## Windows (Task Scheduler)

```bash
cd ~/your-project
dreamd service install
```

This writes a Task Scheduler 1.2 XML to
`%USERPROFILE%\AppData\Roaming\dreamd\dev.dreamd.dreamd.xml` — a `LogonTrigger`
task named `dev.dreamd.dreamd`, `InteractiveToken` / `LeastPrivilege` (never
`HighestAvailable`), whose `Actions/Exec` is this binary + `watch` with
`WorkingDirectory` = the project root — and registers it:

```text
schtasks /Create /TN dev.dreamd.dreamd /XML %USERPROFILE%\AppData\Roaming\dreamd\dev.dreamd.dreamd.xml
```

It is a scheduled task, not a Windows Service: no `sc.exe`, no SCM, no detached
process, no PID file. The trigger is **logon**, not boot, so the task runs in
your own interactive session — the analogue of the LaunchAgent's `RunAtLoad`,
not of a system daemon.

`install` also mints the daemon-home token `%USERPROFILE%\.agent\auth.json`:
32 cryptographically random bytes rendered as 64 lowercase hex characters in
`{"token":"…"}`. Straight after writing it, `install` runs

```text
icacls %USERPROFILE%\.agent\auth.json /inheritance:r /grant:r <your SID>:F
```

so inheritance is stripped and only your SID keeps full control. The token is
never printed and never logged — `install` prints the two paths it wrote and
the task name it registered, nothing else.

As on macOS, `--force` **is** the overwrite confirmation:

```bash
dreamd service install --force
```

Without it, an existing task XML makes `install` exit 2 naming the path and the
flag: nothing is rewritten, `schtasks` is never spawned, and an existing
`auth.json` is left exactly as it was. With it, the XML is rewritten, the token
is **rotated**, and `/F` is added to the `schtasks /Create` line.

The other verbs are thin wrappers over `schtasks`:

```bash
dreamd service start          # schtasks /Run /TN dev.dreamd.dreamd
dreamd service restart        # schtasks /End … (best effort), then /Run
dreamd service status         # schtasks /Query /TN dev.dreamd.dreamd /FO LIST /V
dreamd service uninstall      # schtasks /Delete /TN … /F, then remove the XML
```

`install` itself deliberately does **not** `/Run` the task.

There is no npx route on native Windows. The `dreamd-mcp` shim ships prebuilt
binaries for Linux x86_64 and macOS only; on `win32` it exits 1 and points you
at WSL2 before it forwards anything. Run these verbs from a `dreamd.exe` you
built from source or took from a GitHub release — see
[windows.md](./windows.md).

**`dreamd watch` boots on Windows as of AILAB-192**, and the token this
`install` just minted is what it needs. `watch` binds `127.0.0.1` on an
ephemeral port, publishes the address to `%USERPROFILE%\.agent\server.json`, and
requires `Authorization: Bearer <token>` from that `auth.json` on every request
— re-read per request, so a `--force` reinstall's rotation takes effect without
a restart. It only ever *reads* the file: a missing or malformed `auth.json`
makes `watch` exit **1** pointing back at `dreamd service install`. `dreamd mcp`
serves its Remote backend over that same loopback TCP when the daemon is up, and
still exits 2 when it is not. The verbs above still report what Task Scheduler
thinks, not what the daemon did: a `start` whose `watch` exited can leave
`status` at `stopped`, and a task Task Scheduler calls `Running` is not proof
the API is answering — `dreamd status` is the daemon-liveness question. Learn,
the dream cycle, and the Tantivy index run on that daemon. The directory flush
is not a power-loss proof. There is no prebuilt `dreamd-mcp` Windows binary —
see [windows.md](./windows.md). `dreamd init`
does register the project on Windows, which is what `POST /api/v1/learn` needs.
A second init, when `.agent/` already exists, leaves the store as-is and
registers the project if the registry entry is missing.

## Restart is a bounce, not a reinstall

`dreamd service restart` restarts the **supervised process** and nothing else.
It never rewrites the unit or the plist, so `ExecStart` / `ProgramArguments`
stays the binary path captured at `dreamd service install`. That is exactly
what you want after upgrading a binary **in place** — `cargo install --path
crates/dreamd-cli` over the same path, say: the path is unchanged, so a bounce
picks up the new build. If the binary **moved** — an npx cache bump, a
different install prefix — restart would just relaunch the old path, so rerun
`dreamd service install` (`--force` on macOS and Windows) first.

`dreamd update` keeps the cached binary an installed service names, so the
service still starts after an update, and prints the commands that move the
service to the new version: `service install` from the project the service
serves, then `service restart`. If the binary a service names is gone,
`update`, `dreamd status` and `dreamd doctor` say so with the same commands,
and `doctor` exits 1.

`dreamd update --restart` is a different verb. Every `dreamd update` stops local
`mcp` / `watch` processes — `--restart` only says so out loud — and that includes
the one the service supervises, which runs under your `HOME`. Nothing is brought
back automatically: start a foreground `dreamd watch` again, reload your MCP
harness for the servers it spawns, and run `dreamd service restart` for the
service. When `update` stopped a `watch`, its restart contract names the command
that starts it again, in the form you run dreamd.

If no unit / LaunchAgent was ever installed, `restart` fails exactly the way
`start` does: the supervisor's own error, exit 1. A host with no supervisor at
all still exits 2 and points you at foreground `dreamd watch`.

## Which project the service serves

The unit's `WorkingDirectory` (the plist's `WorkingDirectory`) is the project
root discovered from your current directory at install time: the nearest
ancestor of that directory that contains a `.agent/` directory — that is, a
project where `dreamd init` has already been run. Without one, `install` exits
2 with:

```text
no .agent/ directory found. Run `dreamd init` first.
```

`dreamd watch` needs the project root too: with none it exits 2, and under a
supervisor that becomes a restart loop. Always run `install` from inside the
project.

There is one service per user, so it points at one project at a time. To move
it, `cd` into the other project and reinstall — silently on Linux, with
`--force` on macOS and Windows. The daemon still answers requests for other
project roots (every request names its root in `X-Agent-Root`, see
[http-api.md](./http-api.md)); the working directory decides which project the
daemon boots in and pins at start.

## Via npx

```bash
npx -y dreamd-mcp service install
npx -y dreamd-mcp service start
npx -y dreamd-mcp service restart
```

On Linux and macOS the shim forwards `service` to the native binary (it has no
Windows binary to forward to — see above). The `ExecStart` /
`ProgramArguments` path written into the unit is that binary's own resolved
path (`current_exe`, canonicalized) — under `npx` that is the cached native
`dreamd` the shim downloaded (`~/.cache/dreamd-mcp/<version>/dreamd`), not
`npx` or `node`. That directory is per version. `dreamd uninstall` clears it,
and `dreamd update` removes every version's directory but its own and the one
an installed service names. So after an uninstall, or a new `dreamd-mcp`
release, reinstall the service so the unit points at the binary you run now (`--force`
on macOS).

## Fallback: foreground `dreamd watch`

The service is a convenience around the same foreground process:

```bash
cd ~/your-project
dreamd watch                  # or: npx -y dreamd-mcp watch
```

Use this when there is no systemd user instance, on a headless macOS session,
or whenever you would rather see the daemon in a terminal. On Unix it binds the
same socket, writes the same log, and is exactly what the service supervises.
On Windows it is the same fallback and the same log, with a different transport
and one precondition: `dreamd watch` binds loopback TCP instead of a Unix socket, and
needs the `auth.json` that `dreamd service install` mints — without it, it exits
1 whether you run it yourself or the scheduled task runs it for you. See
[windows.md](./windows.md).

## Removing the service

```bash
dreamd service uninstall
```

On Linux that is `systemctl --user disable --now dreamd.service`, removing
`~/.config/systemd/user/dreamd.service`, then `systemctl --user daemon-reload`.
On macOS it is `launchctl bootout gui/$(id -u)/dev.dreamd.dreamd` and removing
`~/Library/LaunchAgents/dev.dreamd.dreamd.plist`. On Windows it is a best-effort
`schtasks /Delete /TN dev.dreamd.dreamd /F` followed by removing
`%USERPROFILE%\AppData\Roaming\dreamd\dev.dreamd.dreamd.xml`; `auth.json` is
left in place unless you also pass `--purge`. It is idempotent — a service that
is already gone is not an error — and it prints what it removed and what it
kept:

```text
removed: /home/you/.config/systemd/user/dreamd.service
preserved: /home/you/.agent (daemon home)
preserved: per-project .agent/ stores
```

**By default nothing is deleted but the service entry itself.** Your memory is
untouched: every project's `.agent/` store, and the daemon home `~/.agent/`
with its registry, socket and `dreamd.log`.

To also delete the daemon home, add `--purge`:

```bash
dreamd service uninstall --purge --yes
```

`--purge` removes `~/.agent/` — the registry, the socket and `dreamd.log` (and,
on Windows, `auth.json`) — and nothing else. It **never** touches a per-project `<repo>/.agent/` store; to
clear one of those, see the *Full fresh store* row in
[troubleshooting.md](./troubleshooting.md#how-do-i-reset-or-clear-memory).
Because it is destructive it asks first, like `dreamd reset workspace`: pass
`--yes`, or answer `y` at the prompt. Without `--yes` on a non-interactive
stdin it refuses and changes nothing.

`--purge` also refuses, before the prompt and with `--yes` too, while the
daemon home holds a project store: an `episodic/` directory in `~/.agent/`, or
a registry entry for your home directory itself. A dreamd before 1.4.0 could
leave one there. It exits 2, changes nothing, and points at
[A project store in the daemon home](./troubleshooting.md#a-project-store-in-the-daemon-home),
which says how to move that store or remove it. `dreamd doctor` and
`dreamd status` print a `daemon_home_store:` line while it is there.

Note this is not `dreamd uninstall`, which is a different verb: that one stops
running `dreamd` processes, drops the socket, unregisters the current project,
and clears the download cache. It asks first (`y` on a tty, or `--yes`).
The systemd unit, LaunchAgent, or scheduled task stays installed; removing it is `dreamd service uninstall`.

If you ever need to undo the service by hand — a unit installed by a build of
`dreamd` you no longer have, say — the equivalent commands are:

```bash
# Linux
systemctl --user disable --now dreamd.service
rm ~/.config/systemd/user/dreamd.service
systemctl --user daemon-reload

# macOS
launchctl bootout gui/$(id -u)/dev.dreamd.dreamd
rm ~/Library/LaunchAgents/dev.dreamd.dreamd.plist

# Windows
schtasks /Delete /TN dev.dreamd.dreamd /F
del %USERPROFILE%\AppData\Roaming\dreamd\dev.dreamd.dreamd.xml
```

## See also

- [../GUIDE.md §5](../GUIDE.md#5-daemon-mode) — running `dreamd watch` by hand
- [troubleshooting.md — Socket permission denied](./troubleshooting.md#socket-permission-denied)
- [../SECURITY.md](../SECURITY.md) — threat model and socket auth
- [../ARCHITECTURE.md §8](../ARCHITECTURE.md#8-unsafe-policy) — why the service supervises a foreground `dreamd watch`

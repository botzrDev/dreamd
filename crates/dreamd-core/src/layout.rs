//! Per-project `.agent/` store + global daemon home (`~/.agent/`) path resolution.
//!
//! Every adapter and call site resolves paths through this module rather than
//! concatenating strings. Two roots exist and must stay distinct:
//!
//! * [`AgentRoot`] — `<project>/.agent/`. Owned by the project, committed to
//!   git (except `.dreamd/`). Multiple instances coexist across projects.
//! * [`DaemonHome`] — `~/.agent/`. Owned by the user's daemon process. Holds
//!   the unix socket, registry, auth token, the published loopback address
//!   (AILAB-192), and log. Never lives inside a project store.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Errors returned by [`AgentRoot::discover`].
///
/// Kept deliberately small — `NotFound` is the only failure mode the ancestor
/// walk surfaces. Add variants as new resolver callers need them.
#[derive(Debug, Error)]
pub enum LayoutError {
    /// No `.agent/` directory was found in `start` or any of its ancestors.
    #[error("no .agent/ directory found in start path or any ancestor")]
    NotFound,
}

/// Per-project memory store rooted at `<project_root>/.agent/`.
///
/// Cheap to clone; holds only the project root path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AgentRoot {
    project_root: PathBuf,
}

impl AgentRoot {
    /// Bind to a project root. The `.agent/` directory is the child of this path.
    pub fn new(project_root: impl Into<PathBuf>) -> Self {
        Self {
            project_root: project_root.into(),
        }
    }

    /// Walk ancestors of `start` looking for a directory that contains
    /// `.agent/`, and bind to the first one found.
    ///
    /// This finds an **existing store**. [`find_project_root`] is the other
    /// walk: it finds a repo sentinel (`.git/`, `Cargo.toml`, …) for
    /// `dreamd init`, before any store exists. The two answer different
    /// questions and stay separate.
    ///
    /// Used by post-init commands (e.g. `dreamd reset workspace`) that
    /// must operate against the *existing* store rather than the project-root
    /// sentinel set `dreamd init` uses. Symlinks in the walk are followed via
    /// `Path::exists`.
    ///
    /// The daemon home (`$HOME/.agent`, [`home_dir`]) is never a project
    /// store, so the walk skips it and goes on (DRM-101). Without the skip,
    /// every folder under `$HOME` with no store of its own would bind to
    /// `$HOME`, and a write there would land in the daemon home.
    pub fn discover(start: &Path) -> Result<Self, LayoutError> {
        let daemon_home = home_dir().map(|home| home.join(".agent"));
        Self::discover_with(start, daemon_home.as_deref())
    }

    /// [`Self::discover`] with the daemon home passed in, so a test can use a
    /// fake one. An ancestor whose `.agent/` is `daemon_home` ([`same_dir`])
    /// is skipped. `None` skips nothing.
    pub fn discover_with(start: &Path, daemon_home: Option<&Path>) -> Result<Self, LayoutError> {
        for dir in start.ancestors() {
            let agent = dir.join(".agent");
            if !agent.exists() {
                continue;
            }
            if daemon_home.is_some_and(|home| same_dir(&agent, home)) {
                continue;
            }
            return Ok(Self::new(dir));
        }
        Err(LayoutError::NotFound)
    }

    /// The project root this store is bound to (the parent of `.agent/`).
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// `<project>/.agent/`
    pub fn agent_dir(&self) -> PathBuf {
        self.project_root.join(".agent")
    }

    /// `<project>/.agent/working/` — short-lived plans and in-flight task context.
    pub fn working_dir(&self) -> PathBuf {
        self.agent_dir().join("working")
    }

    /// `<project>/.agent/episodic/` — append-only event log (JSONL).
    pub fn episodic_dir(&self) -> PathBuf {
        self.agent_dir().join("episodic")
    }

    /// `<project>/.agent/semantic/` — consolidated lessons and preferences.
    pub fn semantic_dir(&self) -> PathBuf {
        self.agent_dir().join("semantic")
    }

    /// `<project>/.agent/personal/` — user-private notes. Excluded from LLM
    /// dream-cycle calls unless `--share-personal` is set.
    pub fn personal_dir(&self) -> PathBuf {
        self.agent_dir().join("personal")
    }

    /// `<project>/.agent/skills/` — reusable skill definitions.
    pub fn skills_dir(&self) -> PathBuf {
        self.agent_dir().join("skills")
    }

    /// `<project>/.agent/protocols/` — collaboration protocols / playbooks.
    pub fn protocols_dir(&self) -> PathBuf {
        self.agent_dir().join("protocols")
    }

    /// `<project>/.agent/.dreamd/` — daemon-private state for this project
    /// (WAL, state.json, cached indexes). Gitignored by `dreamd init`.
    pub fn dreamd_dir(&self) -> PathBuf {
        self.agent_dir().join(".dreamd")
    }

    /// `<project>/.agent/episodic/AGENT_LEARNINGS.jsonl` — the canonical
    /// append-only event log. Appends go through the coordinator; the CLI
    /// rewrites (`forget`, `archive`, `memory checkout`) run in-process under
    /// the project writer lock (see ARCHITECTURE.md "Load-bearing decisions" §1).
    pub fn episodic_jsonl(&self) -> PathBuf {
        self.episodic_dir().join("AGENT_LEARNINGS.jsonl")
    }

    /// `<project>/.agent/semantic/LESSONS.md` — consolidated lesson output of
    /// the dream cycle. Replaced atomically.
    pub fn lessons_md(&self) -> PathBuf {
        self.semantic_dir().join("LESSONS.md")
    }

    /// `<project>/.agent/working/WORKSPACE.md` — short-lived plan + in-flight
    /// task context the agent edits during a session. Replaced atomically.
    pub fn workspace_md(&self) -> PathBuf {
        self.working_dir().join("WORKSPACE.md")
    }

    /// `<project>/.agent/personal/PREFERENCES.md` — user-private preferences.
    /// Excluded from LLM dream-cycle calls unless `--share-personal` is set.
    /// Replaced atomically.
    pub fn preferences_md(&self) -> PathBuf {
        self.personal_dir().join("PREFERENCES.md")
    }

    /// `<project>/.agent/personal/DECISIONS.md` — user-private decision log.
    /// Excluded from LLM dream-cycle calls unless `--share-personal` is set.
    /// Replaced atomically.
    pub fn decisions_md(&self) -> PathBuf {
        self.personal_dir().join("DECISIONS.md")
    }

    /// `<project>/.agent/.dreamd/state.json` — per-project daemon state.
    ///
    /// Schema is [`DaemonState`](crate::daemon_state::DaemonState). `dreamd init`
    /// scaffolds it (its locked stdout reads
    /// "initialized .agent/.dreamd/state.json" verbatim against this path);
    /// every later change goes through
    /// [`update_daemon_state`](crate::daemon_state::update_daemon_state).
    /// Distinct from `~/.agent/registry.toml` (DaemonHome) — there is no
    /// daemon-home `state.json` file.
    pub fn state_json(&self) -> PathBuf {
        self.dreamd_dir().join("state.json")
    }

    /// `<project>/.agent/.dreamd/agent.log`. No production caller. The daemon
    /// log is `~/.agent/dreamd.log` (`DaemonHome::log_file`).
    pub fn agent_log(&self) -> PathBuf {
        self.dreamd_dir().join("agent.log")
    }

    /// `<project>/.agent/.dreamd/project_token` — this project's daemon token
    /// (DMD-131, [`crate::project_token`]). Gitignored with the rest of
    /// `.dreamd/`, so it never travels with the repo.
    pub fn project_token(&self) -> PathBuf {
        self.dreamd_dir().join("project_token")
    }

    /// `<project>/.agent/.dreamd/clients/`: this project's registered client
    /// keys and their register and revoke log (DMD-253,
    /// [`crate::clients`]). Gitignored with the rest of `.dreamd/`.
    pub fn clients_dir(&self) -> PathBuf {
        self.dreamd_dir().join("clients")
    }

    /// `<project>/.agent/.dreamd/dream_in_progress.wal` — the dream cycle's
    /// redo WAL. Exists only between a cycle's commit point and the end of its
    /// apply; a writer that finds it when taking the project lock rolls the
    /// cycle forward.
    pub fn wal_path(&self) -> PathBuf {
        self.dreamd_dir().join("dream_in_progress.wal")
    }

    /// `<project>/.agent/.dreamd/stage/` — one `<cycle>/` directory per dream
    /// cycle or forget, holding its outputs until the redo WAL commits them.
    pub fn stage_dir(&self) -> PathBuf {
        self.dreamd_dir().join("stage")
    }

    /// `<project>/.agent/.dreamd/snapshots/` — archived episodic decay snapshots.
    /// Gitignored via the existing `GITIGNORE_SNIPPET` (`.dreamd/` is excluded).
    pub fn snapshots_dir(&self) -> PathBuf {
        self.dreamd_dir().join("snapshots")
    }

    /// `<project>/.agent/.dreamd/branches/` — `branches/1.0` tree
    /// (`docs/branching.md`, BZR-160 writer). Not the decay archive.
    pub fn branches_dir(&self) -> PathBuf {
        self.dreamd_dir().join("branches")
    }

    /// `<project>/.agent/.dreamd/branches/objects/` — one `<id>/` per snapshot object.
    pub fn branches_objects_dir(&self) -> PathBuf {
        self.branches_dir().join("objects")
    }

    /// `<project>/.agent/.dreamd/branches/refs/` — one two-line file per ref.
    pub fn branches_refs_dir(&self) -> PathBuf {
        self.branches_dir().join("refs")
    }

    /// `<project>/.agent/.dreamd/provenance/` — the provenance ledger tree
    /// (BZR-154 format, BZR-155 writer). Not `snapshots/`, not `branches/`.
    pub fn provenance_dir(&self) -> PathBuf {
        self.dreamd_dir().join("provenance")
    }

    /// `<project>/.agent/.dreamd/provenance/ledger.jsonl` — append-only edges.
    pub fn provenance_ledger(&self) -> PathBuf {
        self.provenance_dir()
            .join(crate::provenance::LEDGER_FILE_NAME)
    }

    /// `<project>/.agent/.dreamd/provenance/roots.jsonl` — append-only stored
    /// roots of the ledger (DMD-125), one line per dream cycle or forget commit.
    pub fn provenance_roots(&self) -> PathBuf {
        self.provenance_dir()
            .join(crate::provenance::ROOTS_FILE_NAME)
    }

    /// `<project>/.agent/.dreamd/provenance/labels.jsonl`: one append-only
    /// trust label evidence line per event (DMD-250).
    pub fn provenance_labels(&self) -> PathBuf {
        self.provenance_dir().join(crate::labels::LABELS_FILE_NAME)
    }

    /// `<project>/.agent/.dreamd/provenance/removals.jsonl`: append-only
    /// signed removal records, one per `dreamd forget` that cleared anything
    /// (DMD-143).
    pub fn provenance_removals(&self) -> PathBuf {
        self.provenance_dir()
            .join(crate::provenance::REMOVALS_FILE_NAME)
    }

    /// `<project>/.agent/.dreamd/provenance/review.jsonl`: append-only
    /// decisions of the opt-in lesson review (DMD-129).
    pub fn provenance_review(&self) -> PathBuf {
        self.provenance_dir().join(crate::review::REVIEW_FILE_NAME)
    }

    /// `<project>/.agent/held/`: lessons held for review (DMD-129), one
    /// Markdown file each. Not under `.dreamd/`, so git tracks it and a
    /// review can happen in a pull request.
    pub fn held_dir(&self) -> PathBuf {
        self.agent_dir().join("held")
    }

    /// `<project>/.agent/.dreamd/snapshots/<date>.jsonl`
    /// `date` is caller-supplied as `"YYYY-MM-DD"` — no wall-clock calls here.
    pub fn snapshot_file(&self, date: &str) -> PathBuf {
        self.snapshots_dir().join(format!("{date}.jsonl"))
    }

    /// Seven `.agent/` paths, in canonical order. `dreamd init` creates
    /// `working`, `episodic`, `semantic`, `personal`, and `.dreamd`. It does
    /// not create `skills/` or `protocols/`.
    pub fn subdirs(&self) -> [PathBuf; 7] {
        [
            self.working_dir(),
            self.episodic_dir(),
            self.semantic_dir(),
            self.personal_dir(),
            self.skills_dir(),
            self.protocols_dir(),
            self.dreamd_dir(),
        ]
    }
}

impl std::fmt::Display for AgentRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.project_root.display())
    }
}

/// `true` when `a` and `b` name the same directory, however each is spelled:
/// relative or absolute, through a symlink or not (DRM-101).
///
/// A path that exists compares by its canonical form. A path that does not
/// exist yet compares by its canonical parent plus its last component, so
/// `dreamd init` can tell that the store it would create is the daemon home
/// before either exists. Two paths that cannot both be resolved are not the
/// same.
pub fn same_dir(a: &Path, b: &Path) -> bool {
    fn key(path: &Path) -> Option<PathBuf> {
        if let Ok(canonical) = std::fs::canonicalize(path) {
            return Some(canonical);
        }
        let absolute = std::path::absolute(path).ok()?;
        let parent = std::fs::canonicalize(absolute.parent()?).ok()?;
        Some(parent.join(absolute.file_name()?))
    }
    match (key(a), key(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Repo sentinels [`find_project_root`] looks for.
const ROOT_SENTINELS: &[&str] = &[".git", "Cargo.toml", "package.json", "pyproject.toml"];

/// Walk up from `start` looking for a project-root sentinel (`.git/`,
/// `Cargo.toml`, `package.json`, `pyproject.toml`).
///
/// This finds a **repo sentinel** for `dreamd init` (and `setup` /
/// `uninstall`, which must agree with init on where the project is). It does
/// not look for `.agent/`; [`AgentRoot::discover`] is the walk that finds an
/// existing store. Do not merge the two.
pub fn find_project_root(start: &Path) -> Option<PathBuf> {
    let mut cur: Option<&Path> = Some(start);
    while let Some(dir) = cur {
        for sentinel in ROOT_SENTINELS {
            if dir.join(sentinel).exists() {
                return Some(dir.to_path_buf());
            }
        }
        cur = dir.parent();
    }
    None
}

/// This process's home directory, or `None` — the one place dreamd reads
/// `HOME` (and, on Windows, `USERPROFILE`). The environment reads live here;
/// the decision lives in [`resolve_home_from_vars`], which is what makes the
/// decision testable on any host.
pub fn home_dir() -> Option<PathBuf> {
    resolve_home_from_vars(
        std::env::var_os("HOME"),
        std::env::var_os("USERPROFILE"),
        cfg!(windows),
    )
}

/// `$HOME`, falling back on Windows **only** to `%USERPROFILE%` when `$HOME`
/// is unset or empty. Native `cmd.exe` and PowerShell set `USERPROFILE` and
/// no `HOME` at all, so without this `dreamd service install` (AILAB-203)
/// would never find `~/.agent` on the one OS whose service path depends on
/// it; Git-Bash and WSL do set `HOME`, and it keeps winning there. Unix
/// never consults `USERPROFILE`.
///
/// Driven by a `windows` **argument** rather than a `#[cfg(windows)]` branch
/// on purpose. A cfg-gated fallback would never be compiled, let alone
/// executed, by the Linux checks that gate every merge — a Windows-only path
/// nobody can run is how a Windows-only bug ships. As a parameter, both
/// answers are ordinary unit tests on any host.
///
/// `HOME` set but *empty* is a real, ordinary environment: `env -i`, a
/// systemd unit with `Environment=HOME=`, a Docker `ENV HOME=`, several CI
/// runners. `var_os` returns `Some("")` for it, and every derived path then
/// silently becomes **relative** — `.agent`, `.cache/dreamd-mcp`,
/// `.npm/_npx` — which resolves against whatever directory the command happens
/// to be run from.
///
/// For the `dreamd update` process-stop sweep (AILAB-584) that is not a
/// cosmetic bug: a relative `cache_dir` is canonicalized against this
/// process's cwd, so a process whose executable sits under
/// `$PWD/.cache/dreamd-mcp` is attributed to this install and gets
/// SIGTERMed no matter whose `$HOME` it serves — the cross-home kill, re-opened
/// by a blank variable (reproduced under `env HOME= dreamd update`). For
/// `uninstall` it is worse still: `resolve_npx_dir` would hand the scoped npx
/// clear `./.npm/_npx`, and it *deletes* what it finds there.
///
/// Empty is therefore treated exactly like unset everywhere, and — since a
/// blank `%USERPROFILE%` derails a path in precisely the same way — that rule
/// applies to both variables here, not just to `HOME`. Callers already have a
/// defined "no home directory" behavior (skip with a note, refuse, or exit 2),
/// which is the correct answer for a process that genuinely has no home.
pub fn resolve_home_from_vars(
    home: Option<OsString>,
    userprofile: Option<OsString>,
    windows: bool,
) -> Option<PathBuf> {
    fn non_empty(value: Option<OsString>) -> Option<PathBuf> {
        value.filter(|v| !v.is_empty()).map(PathBuf::from)
    }
    non_empty(home).or_else(|| {
        if windows {
            non_empty(userprofile)
        } else {
            None
        }
    })
}

/// Global daemon home at `~/.agent/`. Holds the unix socket, project registry,
/// auth token, the published loopback address (AILAB-192), the log file, and
/// the one-time setup star notice. Must be a separate directory from any
/// project's `.agent/` store — co-locating them would let a project's git
/// history leak the auth token.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DaemonHome {
    home: PathBuf,
}

impl DaemonHome {
    /// Bind to a daemon home directory (normally `~/.agent/`).
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    /// The daemon home directory itself.
    pub fn root(&self) -> &Path {
        &self.home
    }

    /// `~/.agent/dreamd.sock` — unix domain socket the daemon binds.
    /// Permissions must be `0600` (ARCHITECTURE.md §5).
    pub fn socket_path(&self) -> PathBuf {
        self.home.join("dreamd.sock")
    }

    /// `~/.agent/registry.toml` — known project `.agent/` roots.
    pub fn registry_toml(&self) -> PathBuf {
        self.home.join("registry.toml")
    }

    /// `~/.agent/registry.toml.lock` — flock target that serializes the
    /// registry read-modify-write shared by `dreamd init` and
    /// `dreamd ... uninstall` (AILAB-161). Held via
    /// [`io::lock_exclusive`](crate::io::lock_exclusive); never unlinked,
    /// because `flock` is advisory and keyed on the open file description, so
    /// removing the path would let a writer holding the old inode run
    /// concurrently with one that re-created it.
    pub fn registry_lock(&self) -> PathBuf {
        self.home.join("registry.toml.lock")
    }

    /// `~/.agent/auth.json` — bearer token for the Windows loopback TCP transport.
    pub fn auth_json(&self) -> PathBuf {
        self.home.join("auth.json")
    }

    /// `~/.agent/provenance_key.json`: the user's Ed25519 provenance signing
    /// key (DMD-38), mode `0600`. Never inside a project store, so the key
    /// never reaches a project's git history, a branch object or a copy of
    /// the store. It is not the bearer token in [`Self::auth_json`].
    pub fn provenance_key(&self) -> PathBuf {
        self.home.join("provenance_key.json")
    }

    /// `~/.agent/server.json` — the loopback TCP address the Windows daemon
    /// publishes so clients can find it (AILAB-192).
    ///
    /// Sits next to [`Self::auth_json`] for the same reason: the daemon home is
    /// never inside a project store (see
    /// `daemon_home_is_never_inside_a_project_store`), so neither the token nor
    /// the port can leak into a project's git history.
    ///
    /// Written with `std::fs::write`, not
    /// [`io::write_atomic`](crate::io::write_atomic). This file is a discardable
    /// address hint the daemon rewrites on every bind, not memory state.
    pub fn server_json(&self) -> PathBuf {
        self.home.join("server.json")
    }

    /// `~/.agent/dreamd.log` — the log of the daemon on the default socket.
    pub fn log_file(&self) -> PathBuf {
        self.home.join("dreamd.log")
    }

    /// The daemon log for a daemon bound at `socket` (DRM-119): `log_file()` for
    /// the default socket, else the socket's path with `.log` appended
    /// (`/x/dev.sock` → `/x/dev.sock.log`).
    pub fn log_file_for(&self, socket: &Path) -> PathBuf {
        if socket == self.socket_path() {
            return self.log_file();
        }
        let mut name = socket.as_os_str().to_owned();
        name.push(".log");
        PathBuf::from(name)
    }

    /// `~/.agent/star-asked` — present after `dreamd setup` has printed its
    /// one-time star line. The file is a notice, not memory. Deleting it
    /// asks again on the next setup.
    pub fn star_asked(&self) -> PathBuf {
        self.home.join("star-asked")
    }

    /// `~/.agent/episodic/`: a store's log dir, here only if a dreamd before 1.4.0 used it (DRM-101).
    pub fn stray_episodic_dir(&self) -> PathBuf {
        self.home.join("episodic")
    }

    /// `~/.agent/episodic/AGENT_LEARNINGS.jsonl`: that stray store's log (DRM-101).
    pub fn stray_episodic_jsonl(&self) -> PathBuf {
        self.stray_episodic_dir().join("AGENT_LEARNINGS.jsonl")
    }
}

/// Snippet appended to a project's `.gitignore` by `dreamd init`.
///
/// Only `.dreamd/` and `captures/` are ignored. `.dreamd/` is derived state;
/// `captures/` holds captured tool output, which stays on the machine that
/// captured it (DMD-101, SPEC v0.3). Episodic, semantic, and personal content
/// are meant to be committed so memory travels with the repo. The leading `/`
/// anchors the pattern at the repo root — a project store is, by definition,
/// at the repo root, so the pattern must not match a nested
/// `something/.agent/.dreamd/` the user might create elsewhere in the tree.
pub const GITIGNORE_SNIPPET: &str = "/.agent/.dreamd/\n/.agent/captures/\n";

/// Byte-exact contents of `working/WORKSPACE.md` as scaffolded by `dreamd init`
/// and re-written by `dreamd reset workspace`. One definition
/// of "fresh workspace" — reset equals init for this file.
pub const DEFAULT_WORKSPACE_MD: &str =
    "Reserved for agent scratch state. The dream cycle does not read or write this file.\n";

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> AgentRoot {
        AgentRoot::new("/tmp/proj")
    }

    #[test]
    fn agent_root_path_methods_resolve_under_agent_dir() {
        let r = root();
        let agent = PathBuf::from("/tmp/proj/.agent");
        let cases: &[(&str, PathBuf)] = &[
            ("agent_dir", agent.clone()),
            ("working_dir", agent.join("working")),
            ("episodic_dir", agent.join("episodic")),
            ("semantic_dir", agent.join("semantic")),
            ("personal_dir", agent.join("personal")),
            ("skills_dir", agent.join("skills")),
            ("protocols_dir", agent.join("protocols")),
            ("dreamd_dir", agent.join(".dreamd")),
            (
                "episodic_jsonl",
                agent.join("episodic/AGENT_LEARNINGS.jsonl"),
            ),
            ("lessons_md", agent.join("semantic/LESSONS.md")),
            ("state_json", agent.join(".dreamd/state.json")),
            ("workspace_md", agent.join("working/WORKSPACE.md")),
            ("preferences_md", agent.join("personal/PREFERENCES.md")),
            ("decisions_md", agent.join("personal/DECISIONS.md")),
            ("agent_log", agent.join(".dreamd/agent.log")),
        ];
        for (name, expected) in cases {
            let actual = match *name {
                "agent_dir" => r.agent_dir(),
                "working_dir" => r.working_dir(),
                "episodic_dir" => r.episodic_dir(),
                "semantic_dir" => r.semantic_dir(),
                "personal_dir" => r.personal_dir(),
                "skills_dir" => r.skills_dir(),
                "protocols_dir" => r.protocols_dir(),
                "dreamd_dir" => r.dreamd_dir(),
                "episodic_jsonl" => r.episodic_jsonl(),
                "lessons_md" => r.lessons_md(),
                "state_json" => r.state_json(),
                "workspace_md" => r.workspace_md(),
                "preferences_md" => r.preferences_md(),
                "decisions_md" => r.decisions_md(),
                "agent_log" => r.agent_log(),
                other => panic!("unknown path case: {other}"),
            };
            assert_eq!(actual, *expected, "{name}");
        }
    }

    #[test]
    fn agent_root_display_shows_project_root() {
        assert_eq!(root().to_string(), "/tmp/proj");
    }

    #[test]
    fn subdirs_returns_seven_distinct_canonical_paths() {
        let r = root();
        let dirs = r.subdirs();
        assert_eq!(dirs.len(), 7);
        assert_eq!(dirs[0], r.working_dir());
        assert_eq!(dirs[6], r.dreamd_dir());
        // All distinct.
        for i in 0..dirs.len() {
            for j in (i + 1)..dirs.len() {
                assert_ne!(dirs[i], dirs[j]);
            }
        }
    }

    #[test]
    fn snapshot_file_is_under_dreamd_dir() {
        let r = root();
        assert_eq!(
            r.snapshot_file("2026-05-24"),
            PathBuf::from("/tmp/proj/.agent/.dreamd/snapshots/2026-05-24.jsonl"),
        );
        assert!(r.snapshot_file("2026-05-24").starts_with(r.dreamd_dir()));
    }

    #[test]
    fn agent_root_accepts_relative_paths() {
        let r = AgentRoot::new("relative/proj");
        assert_eq!(r.agent_dir(), PathBuf::from("relative/proj/.agent"));
    }

    #[test]
    fn daemon_home_resolves_all_files() {
        let h = DaemonHome::new("/home/u/.agent");
        assert_eq!(h.root(), Path::new("/home/u/.agent"));
        assert_eq!(h.socket_path(), PathBuf::from("/home/u/.agent/dreamd.sock"));
        assert_eq!(
            h.registry_toml(),
            PathBuf::from("/home/u/.agent/registry.toml"),
        );
        assert_eq!(h.auth_json(), PathBuf::from("/home/u/.agent/auth.json"));
        // AILAB-192: the published loopback address lives beside the token, in
        // the daemon home — never in a project store.
        assert_eq!(h.server_json(), PathBuf::from("/home/u/.agent/server.json"));
        assert_eq!(h.log_file(), PathBuf::from("/home/u/.agent/dreamd.log"));
        assert_eq!(h.star_asked(), PathBuf::from("/home/u/.agent/star-asked"),);
    }

    /// DRM-119 test 3: the default socket keeps `dreamd.log`; any other
    /// socket logs beside itself.
    #[test]
    fn the_log_follows_the_socket() {
        let h = DaemonHome::new("/home/u/.agent");
        assert_eq!(h.log_file_for(&h.socket_path()), h.log_file());
        assert_eq!(
            h.log_file_for(Path::new("/x/dev.sock")),
            PathBuf::from("/x/dev.sock.log")
        );
        assert_eq!(
            h.log_file_for(Path::new("/x/dreamd")),
            PathBuf::from("/x/dreamd.log")
        );
    }

    #[test]
    fn daemon_home_is_never_inside_a_project_store() {
        // Invariant: the daemon's home must not be nested under any project's
        // `.agent/`. Co-locating them risks leaking auth.json into git history.
        let proj = AgentRoot::new("/work/proj-a");
        let daemon = DaemonHome::new("/home/u/.agent");
        assert!(!daemon.root().starts_with(proj.agent_dir()));
        assert!(!daemon.root().starts_with(proj.project_root()));
    }

    #[test]
    fn discover_finds_agent_dir_at_start() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".agent")).unwrap();
        let root = AgentRoot::discover(tmp.path()).expect("discover");
        assert_eq!(root.project_root(), tmp.path());
    }

    #[test]
    fn discover_walks_ancestors_until_agent_dir_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".agent")).unwrap();
        let nested = tmp.path().join("a/b/c");
        std::fs::create_dir_all(&nested).unwrap();
        let root = AgentRoot::discover(&nested).expect("discover");
        assert_eq!(root.project_root(), tmp.path());
    }

    #[test]
    fn discover_returns_not_found_when_no_ancestor_has_agent_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(matches!(
            AgentRoot::discover(&nested),
            Err(LayoutError::NotFound)
        ));
    }

    /// DRM-101 test 1: the daemon home is never a project store. A folder
    /// below it with no store, and the home itself, find none; with no daemon
    /// home the walk is the old one and finds the home.
    #[test]
    fn discover_skips_the_daemon_home() {
        let home = tempfile::tempdir().unwrap();
        let daemon_home = home.path().join(".agent");
        std::fs::create_dir(&daemon_home).unwrap();
        let folder = home.path().join("r02/src");
        std::fs::create_dir_all(&folder).unwrap();
        for start in [folder.as_path(), home.path()] {
            assert!(
                matches!(
                    AgentRoot::discover_with(start, Some(&daemon_home)),
                    Err(LayoutError::NotFound)
                ),
                "{}",
                start.display()
            );
        }
        let old = AgentRoot::discover_with(&folder, None).expect("the old walk");
        assert_eq!(old.project_root(), home.path());
    }

    /// DRM-101 test 2: a project below the daemon home finds its own store,
    /// from the project and from a folder inside it.
    #[test]
    fn discover_finds_a_store_below_the_daemon_home() {
        let home = tempfile::tempdir().unwrap();
        let daemon_home = home.path().join(".agent");
        std::fs::create_dir(&daemon_home).unwrap();
        let proj = home.path().join("proj");
        std::fs::create_dir_all(proj.join(".agent")).unwrap();
        std::fs::create_dir_all(proj.join("src/deep")).unwrap();
        for start in [proj.clone(), proj.join("src/deep")] {
            let root = AgentRoot::discover_with(&start, Some(&daemon_home)).expect("discover");
            assert_eq!(root.project_root(), proj, "{}", start.display());
        }
    }

    /// DRM-101 test 3: the skip compares real directories. A daemon home
    /// spelt through `..`, through a symlink or with `./` is still skipped,
    /// and so is the home reached from a start through the symlink.
    #[cfg(unix)]
    #[test]
    fn discover_skips_the_daemon_home_however_it_is_spelt() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".agent")).unwrap();
        let folder = home.path().join("r02");
        std::fs::create_dir(&folder).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let link = elsewhere.path().join("home-link");
        std::os::unix::fs::symlink(home.path(), &link).unwrap();
        for daemon_home in [
            folder.join("../.agent"),
            link.join(".agent"),
            home.path().join("./.agent"),
        ] {
            assert!(
                matches!(
                    AgentRoot::discover_with(&folder, Some(&daemon_home)),
                    Err(LayoutError::NotFound)
                ),
                "{}",
                daemon_home.display()
            );
        }
        assert!(matches!(
            AgentRoot::discover_with(&link.join("r02"), Some(&home.path().join(".agent"))),
            Err(LayoutError::NotFound)
        ));
    }

    /// DRM-101 test 4: `same_dir` compares the directory, not the spelling.
    #[cfg(unix)]
    #[test]
    fn same_dir_compares_the_real_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let link = tmp.path().join("link-to-a");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        assert!(same_dir(&a, &a), "same");
        assert!(same_dir(&a, &link), "symlink");
        assert!(same_dir(&b.join("../a"), &a), "..");
        assert!(!same_dir(&a, &b), "different");
        // A leaf that does not exist yet compares by its real parent.
        assert!(same_dir(&a.join("new"), &link.join("new")), "missing leaf");
        assert!(
            !same_dir(&a.join("new"), &b.join("new")),
            "missing leaf elsewhere"
        );
        // Neither side can be resolved: not the same, even spelt alike.
        let nowhere = tmp.path().join("no/such/dir");
        assert!(!same_dir(&nowhere, &nowhere), "unresolvable");
    }

    #[test]
    fn empty_home_is_unset_and_userprofile_only_counts_on_windows() {
        // Unix never consults USERPROFILE, so an empty HOME is no home at all.
        assert_eq!(
            resolve_home_from_vars(
                Some(OsString::new()),
                Some(OsString::from("/tmp/up")),
                false
            ),
            None
        );
        // Windows falls back to USERPROFILE because HOME is empty…
        assert_eq!(
            resolve_home_from_vars(Some(OsString::new()), Some(OsString::from("/tmp/up")), true),
            Some(PathBuf::from("/tmp/up"))
        );
        // …and only then: a non-empty HOME still wins.
        assert_eq!(
            resolve_home_from_vars(
                Some(OsString::from("/tmp/home")),
                Some(OsString::from("/tmp/up")),
                true
            ),
            Some(PathBuf::from("/tmp/home"))
        );
    }

    #[test]
    fn gitignore_snippet_targets_only_dreamd_subdir() {
        // Anchored at repo root with leading `/` so it never matches a nested
        // `something/.agent/.dreamd/` the user might create elsewhere.
        assert!(GITIGNORE_SNIPPET.contains("/.agent/.dreamd/"));
        // DMD-101: captured bytes stay on this machine.
        assert!(GITIGNORE_SNIPPET.lines().any(|l| l == "/.agent/captures/"));
        assert!(GITIGNORE_SNIPPET
            .lines()
            .all(|l| l.is_empty() || l.starts_with('/')));
        // Must not ignore the whole .agent/ tree — episodic/semantic/personal
        // are meant to be committed so memory travels with the repo.
        assert!(!GITIGNORE_SNIPPET.lines().any(|l| {
            let t = l.trim();
            t == ".agent" || t == ".agent/" || t == "/.agent" || t == "/.agent/"
        }));
        // Trailing newline so successive appends don't run together.
        assert!(GITIGNORE_SNIPPET.ends_with('\n'));
    }
}

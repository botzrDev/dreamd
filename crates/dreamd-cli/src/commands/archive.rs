//! `dreamd archive --force-unpin <id|--all>` — operator safety valve (WEG-134).
//!
//! Clears the sticky `pinned` flag on episodic entries so the next pruning pass
//! (`dreamd dream` decay) can remove them. This is the manual escape hatch for
//! the pin lifecycle: the dream cycle only ever *unions* pins (WEG-426), so an
//! entry pinned by an external writer stays pinned forever unless an operator
//! force-clears it here.
//!
//! Modeled on [`crate::commands::reset`]: a typed error enum, [`AgentRoot::discover`]
//! for root resolution, and injectable `out`/`err` writers for testability. The
//! read → mutate → rewrite path is the inverse of
//! [`dreamd_core::consolidation::cited_pins`] as `plan_cycle` applies it —
//! force-clear instead of union-set — and reuses the same
//! [`dreamd_core::episodic`] I/O seam
//! ([`read_raw`](dreamd_core::episodic::read_raw) +
//! [`patch_lines`](dreamd_core::episodic::patch_lines) +
//! [`rewrite_atomic`](dreamd_core::episodic::rewrite_atomic)) so no JSONL I/O is
//! hand-rolled and lines it does not unpin keep their bytes.
//!
//! **Daemon-coexistence guard (correctness, not scope):** a live daemon is the
//! store's single writer. A `rewrite_atomic` (temp + rename) underneath it
//! would lose an append it makes between this command's read and its rename.
//! So the command refuses when the daemon probes live and tells the operator
//! to stop it first — a
//! persisted clear is the only correct implementation of "clears the pin
//! flag". The probe is a bounded connect on whichever transport this target
//! uses: UDS (`is_daemon_socket_live`) on Unix, a loopback TCP connect to the
//! address in `~/.agent/server.json` (`tcp_daemon_is_live`) off it
//! (AILAB-192). Behind the probe the command takes the project writer lock,
//! which also refuses an in-process `dreamd mcp` or a daemon the probe cannot
//! see.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;

use dreamd_core::episodic::{self, EpisodicError};
use dreamd_core::writer_lock::{WriterKind, WriterLock, WriterLockError};
use dreamd_core::{AgentRoot, LayoutError};
use dreamd_protocol::EventId;

/// Why a `dreamd archive` run failed.
#[derive(Debug)]
pub enum ArchiveError {
    /// No `.agent/` store found walking up from `cwd`.
    NotFound,
    /// The daemon is live; a rewrite underneath it would be lost.
    DaemonRunning,
    /// The project writer lock is held by another writer, or recovery under
    /// it failed.
    WriterLock(WriterLockError),
    /// `archive` invoked without `--force-unpin` (the only op today).
    ForceUnpinRequired,
    /// `--force-unpin` with neither an event id nor `--all`.
    NoTarget,
    /// Both an event id and `--all` were given.
    IdAndAll,
    /// No episodic entry matches the requested id.
    UnknownId(String),
    /// Failure reading or rewriting the episodic log.
    Episodic(EpisodicError),
    /// Failure writing to the `out`/`err` sinks.
    Io(std::io::Error),
}

impl From<std::io::Error> for ArchiveError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<EpisodicError> for ArchiveError {
    fn from(e: EpisodicError) -> Self {
        Self::Episodic(e)
    }
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no .agent/ directory found"),
            Self::DaemonRunning => write!(f, "daemon is running; stop it first"),
            Self::WriterLock(e) => write!(f, "{e}"),
            Self::ForceUnpinRequired => {
                write!(
                    f,
                    "archive requires --force-unpin (the only archive op today)"
                )
            }
            Self::NoTarget => write!(f, "specify an event id or --all"),
            Self::IdAndAll => write!(f, "cannot combine an id with --all"),
            Self::UnknownId(id) => write!(f, "no entry with id {id}"),
            Self::Episodic(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ArchiveError {}

/// Daemon liveness probe for the resolved socket path. Mirrors
/// `commands::status::daemon_liveness`.
#[cfg(unix)]
fn daemon_liveness(path: &Path) -> bool {
    dreamd_core::server::is_daemon_socket_live(path)
}

/// Non-Unix probe (AILAB-192): `path` is `~/.agent/server.json` and the daemon
/// is a loopback TCP listener, so this reads the published address and attempts
/// a bounded TCP connect to it. A live daemon off Unix holds the JSONL exactly
/// the way a Unix one does, so the coexistence guard must fire there too.
///
/// A stale `server.json` cannot strand the operator: one a `SIGKILL`ed watch
/// left behind still parses, but nothing is listening on the port it names, so
/// the connect fails and `--force-unpin` proceeds. Only a daemon that actually
/// answers blocks the rewrite.
#[cfg(not(unix))]
fn daemon_liveness(path: &Path) -> bool {
    dreamd_core::daemon_client::tcp_daemon_is_live(path)
}

/// `dreamd archive --force-unpin <EVENT_ID | --all>` entry point.
///
/// Validates the flag combination, refuses if a daemon is holding the log, then
/// clears `pinned` on the targeted episodic entries via a single atomic rewrite.
/// One `tracing::warn!` is emitted per cleared id (audit trail). Prints a
/// `N entr{y,ies} unpinned` summary to `out`; `--all` with nothing pinned is a
/// no-op success (`0 entries unpinned`, no rewrite).
///
/// `socket` is the resolved daemon address path — the UDS path on Unix,
/// `~/.agent/server.json` off it (`None` when the home directory cannot be
/// resolved — treated as "no daemon", matching `dreamd status`).
pub fn run(
    cwd: &Path,
    socket: Option<&Path>,
    force_unpin: bool,
    id: Option<&str>,
    all: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), ArchiveError> {
    // `--force-unpin` is the only archive operation today.
    if !force_unpin {
        writeln!(
            err,
            "dreamd: error — archive requires --force-unpin (the only archive operation today)"
        )?;
        return Err(ArchiveError::ForceUnpinRequired);
    }

    // Target must be exactly one of <EVENT_ID> or --all.
    match (id, all) {
        (Some(_), true) => {
            writeln!(err, "dreamd: error — cannot combine an id with --all")?;
            return Err(ArchiveError::IdAndAll);
        }
        (None, false) => {
            writeln!(err, "dreamd: error — specify an event id or --all")?;
            return Err(ArchiveError::NoTarget);
        }
        _ => {}
    }

    let root = match AgentRoot::discover(cwd) {
        Ok(r) => r,
        Err(LayoutError::NotFound) => {
            writeln!(
                err,
                "dreamd: error — no .agent/ directory found. Run `dreamd init` first."
            )?;
            return Err(ArchiveError::NotFound);
        }
    };

    // Refuse while a live daemon holds the log (see the module doc).
    if let Some(sock) = socket {
        if daemon_liveness(sock) {
            writeln!(
                err,
                "dreamd: error — daemon is running; stop it first — dreamd cannot safely \
                 rewrite the log while the daemon holds it."
            )?;
            return Err(ArchiveError::DaemonRunning);
        }
    }

    // Held through the read and the rewrite.
    let _lock = match WriterLock::acquire(&root, WriterKind::Archive) {
        Ok(lock) => lock,
        Err(e) => {
            writeln!(err, "dreamd: error — {e}")?;
            return Err(ArchiveError::WriterLock(e));
        }
    };

    let jsonl = root.episodic_jsonl();
    let raw = episodic::read_raw(&jsonl)?;
    let records = || raw.iter().filter_map(|line| line.parsed.as_ref());

    if let Some(target) = id {
        if !records().any(|e| e.id.as_str() == target) {
            writeln!(err, "dreamd: error — no entry with id {target}")?;
            return Err(ArchiveError::UnknownId(target.to_string()));
        }
    }

    // Collect the ids actually flipped true → false so the audit log and the
    // summary count only real state changes (idempotent clear of an already
    // unpinned entry is a no-op, not an error). One id per pinned line. With
    // no id, `all == true` here (validated above).
    let mut pins: HashMap<EventId, bool> = HashMap::new();
    let mut cleared: Vec<String> = Vec::new();
    for entry in records().filter(|e| e.pinned && id.is_none_or(|t| e.id.as_str() == t)) {
        pins.insert(entry.id.clone(), false);
        cleared.push(entry.id.as_str().to_string());
    }

    // Only touch the file when something changed. `rewrite_atomic`: a one-shot
    // CLI rewrite opens no stage and no WAL (those are the dream cycle's).
    if !cleared.is_empty() {
        let contents = episodic::patch_lines(&raw, &pins, &HashSet::new())?;
        episodic::rewrite_atomic(&jsonl, &contents)?;
    }

    // Audit trail: one WARN per cleared id, only once the rewrite has landed,
    // so a failed rewrite logs no unpin that did not happen (DMD-96, T131-10).
    for cleared_id in &cleared {
        tracing::warn!(event_id = %cleared_id, "archive: force-unpinned episodic entry");
    }

    let n = cleared.len();
    writeln!(out, "{n} entr{} unpinned", if n == 1 { "y" } else { "ies" })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use dreamd_core::episodic::rewrite_atomic;
    use dreamd_protocol::{AgentLearning, EventId};
    use std::fs;
    use std::path::PathBuf;

    // Fixed young timestamp (2025-07-03Z) — irrelevant to unpin, kept realistic.
    const NOW_SEC: i64 = 1751500800;

    /// Distinct valid `evt_` ids for fixtures (26-char Crockford ULID tail).
    fn evt_id(suffix: char) -> String {
        format!("evt_01ARZ3NDEKTSV4RRFFQ69G5FA{suffix}")
    }

    fn learning(suffix: char, pinned: bool) -> AgentLearning {
        AgentLearning {
            x_source: None,
            schema_version: "1.0.0".to_string(),
            id: EventId::parse(&evt_id(suffix)).expect("valid EventId"),
            timestamp: DateTime::<Utc>::from_timestamp(NOW_SEC, 0).expect("valid ts"),
            pain: 5.0,
            importance: 6.0,
            pinned,
            skill_action: "rust::archive".to_string(),
            source_harness: "test-harness".to_string(),
            content: format!("entry {suffix}"),
        }
    }

    /// Scaffold a `.agent/` root under a fresh tempdir and seed the episodic log
    /// with `records`. Returns the root dir (for `cwd`) and the JSONL path.
    fn seed(records: &[AgentLearning]) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(tmp.path());
        let jsonl = root.episodic_jsonl();
        fs::create_dir_all(jsonl.parent().unwrap()).unwrap();
        let bytes: String = records
            .iter()
            .map(|r| format!("{}\n", serde_json::to_string(r).unwrap()))
            .collect();
        rewrite_atomic(&jsonl, bytes.as_bytes()).unwrap();
        (tmp, jsonl)
    }

    fn pinned_of(jsonl: &Path, suffix: char) -> bool {
        let target = evt_id(suffix);
        episodic::read_all(jsonl)
            .unwrap()
            .into_iter()
            .find(|e| e.id.as_str() == target)
            .expect("entry present")
            .pinned
    }

    /// A force-unpin rewrites the log. While `dreamd watch` holds the
    /// project it must refuse, whatever socket path the probe looked at.
    #[cfg(unix)]
    #[test]
    fn force_unpin_refuses_while_watch_holds_the_project() {
        use dreamd_core::writer_lock::{WriterKind, WriterLock};

        let (tmp, _jsonl) = seed(&[
            learning('A', true),
            learning('B', true),
            learning('C', true),
        ]);
        let root = AgentRoot::new(tmp.path());
        dreamd_core::dream_cycle::run_in_process(tmp.path(), NOW_SEC, true, true, false)
            .expect("seed cycle");
        let before = crate::commands::store_bytes(&root);

        let _watch = WriterLock::acquire(&root, WriterKind::Watch).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let r = run(tmp.path(), None, true, None, true, &mut out, &mut err);

        let e = r.unwrap_err();
        assert!(matches!(e, ArchiveError::WriterLock(_)), "got {e:?}");
        let holder = format!("pid {} (watch)", std::process::id());
        assert!(e.to_string().contains(&holder), "{e}");
        let err = String::from_utf8(err).unwrap();
        assert!(
            err.contains(&holder),
            "stderr must name the holder; got {err:?}"
        );
        assert_eq!(crate::commands::store_bytes(&root), before);
    }

    /// A force-unpin whose rewrite fails logs no unpin (DMD-96, T131-10).
    /// A read-only log directory makes the rewrite fail; root ignores the
    /// mode, so the test checks that first and skips under root.
    #[cfg(unix)]
    #[test]
    fn a_failed_unpin_rewrite_logs_no_unpin() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (tmp, jsonl) = seed(&[learning('A', true)]);
        let dir = jsonl.parent().unwrap().to_path_buf();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::write(dir.join("probe"), b"x").is_ok() {
            // Root writes anyway; the rewrite would not fail.
            fs::remove_file(dir.join("probe")).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }

        let captured = Captured::default();
        let sink = captured.clone();
        let subscriber = dreamd_core::observability::build_subscriber(
            Some("warn"),
            dreamd_core::observability::ConsoleFormat::Text { ansi: false },
            move || sink.clone(),
            None::<fn() -> std::io::Sink>,
        );
        let mut out = Vec::new();
        let mut err = Vec::new();
        let result = tracing::subscriber::with_default(subscriber, || {
            run(
                tmp.path(),
                None,
                true,
                Some(&evt_id('A')),
                false,
                &mut out,
                &mut err,
            )
        });
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(result.is_err(), "the rewrite must fail in a read-only dir");
        let logged = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(
            !logged.contains("force-unpinned"),
            "no unpin may be logged when the rewrite failed; got {logged:?}"
        );
        assert!(pinned_of(&jsonl, 'A'), "the entry stays pinned");
    }

    #[test]
    fn display_covers_all_variants() {
        assert_eq!(
            ArchiveError::NotFound.to_string(),
            "no .agent/ directory found"
        );
        assert_eq!(
            ArchiveError::DaemonRunning.to_string(),
            "daemon is running; stop it first"
        );
        assert_eq!(
            ArchiveError::ForceUnpinRequired.to_string(),
            "archive requires --force-unpin (the only archive op today)"
        );
        assert_eq!(
            ArchiveError::NoTarget.to_string(),
            "specify an event id or --all"
        );
        assert_eq!(
            ArchiveError::IdAndAll.to_string(),
            "cannot combine an id with --all"
        );
        assert_eq!(
            ArchiveError::UnknownId("evt_x".to_string()).to_string(),
            "no entry with id evt_x"
        );
        let io = ArchiveError::from(std::io::Error::other("disk full"));
        assert_eq!(io.to_string(), "disk full");
    }

    #[test]
    fn single_id_clears_only_that_pin() {
        let (tmp, jsonl) = seed(&[learning('A', true), learning('B', true)]);

        let mut out = Vec::new();
        let mut err = Vec::new();
        run(
            tmp.path(),
            None,
            true,
            Some(&evt_id('A')),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();

        assert!(!pinned_of(&jsonl, 'A'), "target A must be unpinned");
        assert!(pinned_of(&jsonl, 'B'), "B must be left pinned");
        assert!(String::from_utf8(out).unwrap().contains("1 entry unpinned"));
        assert!(err.is_empty());
    }

    #[test]
    fn all_clears_every_pin() {
        let (tmp, jsonl) = seed(&[
            learning('A', true),
            learning('B', false),
            learning('C', true),
        ]);

        let mut out = Vec::new();
        let mut err = Vec::new();
        run(tmp.path(), None, true, None, true, &mut out, &mut err).unwrap();

        assert!(!pinned_of(&jsonl, 'A'));
        assert!(!pinned_of(&jsonl, 'B'));
        assert!(!pinned_of(&jsonl, 'C'));
        // Only the two that were pinned count as unpinned.
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("2 entries unpinned"));
        assert!(err.is_empty());
    }

    #[test]
    fn all_with_nothing_pinned_is_noop_success() {
        let (tmp, _jsonl) = seed(&[learning('A', false), learning('B', false)]);

        let mut out = Vec::new();
        let mut err = Vec::new();
        run(tmp.path(), None, true, None, true, &mut out, &mut err).unwrap();

        assert!(String::from_utf8(out)
            .unwrap()
            .contains("0 entries unpinned"));
        assert!(err.is_empty());
    }

    #[test]
    fn unknown_id_errors_and_leaves_file_unchanged() {
        let (tmp, jsonl) = seed(&[learning('A', true)]);
        let before = fs::read(&jsonl).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let result = run(
            tmp.path(),
            None,
            true,
            Some(&evt_id('Z')),
            false,
            &mut out,
            &mut err,
        );

        assert!(matches!(result, Err(ArchiveError::UnknownId(_))));
        assert_eq!(fs::read(&jsonl).unwrap(), before, "file must be untouched");
        assert!(out.is_empty());
        let stderr = String::from_utf8(err).unwrap();
        assert!(stderr.contains("no entry with id"));
    }

    #[test]
    fn no_target_errors() {
        let (tmp, _jsonl) = seed(&[learning('A', true)]);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let result = run(tmp.path(), None, true, None, false, &mut out, &mut err);

        assert!(matches!(result, Err(ArchiveError::NoTarget)));
        assert!(out.is_empty());
        assert!(String::from_utf8(err)
            .unwrap()
            .contains("specify an event id or --all"));
    }

    #[test]
    fn id_and_all_errors() {
        let (tmp, _jsonl) = seed(&[learning('A', true)]);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let result = run(
            tmp.path(),
            None,
            true,
            Some(&evt_id('A')),
            true,
            &mut out,
            &mut err,
        );

        assert!(matches!(result, Err(ArchiveError::IdAndAll)));
        assert!(out.is_empty());
        assert!(String::from_utf8(err)
            .unwrap()
            .contains("cannot combine an id with --all"));
    }

    #[test]
    fn force_unpin_absent_errors() {
        let (tmp, _jsonl) = seed(&[learning('A', true)]);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let result = run(
            tmp.path(),
            None,
            false,
            Some(&evt_id('A')),
            false,
            &mut out,
            &mut err,
        );

        assert!(matches!(result, Err(ArchiveError::ForceUnpinRequired)));
        assert!(out.is_empty());
        assert!(String::from_utf8(err).unwrap().contains("--force-unpin"));
    }

    #[test]
    fn missing_agent_dir_is_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let result = run(
            tmp.path(),
            None,
            true,
            Some(&evt_id('A')),
            false,
            &mut out,
            &mut err,
        );
        assert!(matches!(result, Err(ArchiveError::NotFound)));
        assert!(out.is_empty());
        let stderr = String::from_utf8(err).unwrap();
        assert!(stderr.contains("no .agent/ directory found"));
        assert!(stderr.contains("dreamd init"));
    }

    /// BZR-1234: force-unpin flips one member of one line. Every other byte,
    /// unknown members and skipped lines included, is kept.
    #[test]
    fn force_unpin_keeps_unknown_fields_and_skipped_lines() {
        const SKIPPED: &str = "{\"not\":\"a learning\"}\n";
        let (tmp, jsonl) = seed(&[]);
        let a_json = serde_json::to_string(&learning('A', true)).unwrap();
        let a_line = format!("{{\"x_note\":\"keep\",{}\n", &a_json[1..]);
        let b_line = format!(
            "{}\n",
            serde_json::to_string(&learning('B', false)).unwrap()
        );
        fs::write(&jsonl, format!("{a_line}{SKIPPED}{b_line}")).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        run(
            tmp.path(),
            None,
            true,
            Some(&evt_id('A')),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();

        let a_unpinned = a_line.replace("\"pinned\":true", "\"pinned\":false");
        assert_ne!(a_unpinned, a_line);
        assert_eq!(
            fs::read_to_string(&jsonl).unwrap(),
            format!("{a_unpinned}{SKIPPED}{b_line}")
        );
        assert!(String::from_utf8(out).unwrap().contains("1 entry unpinned"));
    }
}

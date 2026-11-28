//! `dreamd undo-cycle <COMMIT> [--dry-run]` (DMD-159): undo one dream cycle's
//! output without `git revert`, from a store with appends, or a forget, after
//! the cycle. The rules are in [`dreamd_core::undo_cycle`].
//!
//! The command refuses while the daemon is live, then takes the project
//! writer lock, plans under it, and writes the plan in one stage. It then
//! refreshes an existing index (the coverage pass adds restored events, and
//! the lesson layer is re-indexed), records the autobiography baseline, and
//! commits the two tracked files as `dreamd: undo cycle <date>` through the
//! same gates as a cycle's commit. A held or skipped commit is reported, and
//! the undo stays on disk.
//!
//! Every refusal happens before anything is written and says what to do.
//! `--dry-run` plans without the lock and writes nothing.

use std::io::Write;
use std::path::Path;

use dreamd_core::autobiography::{self, AutobiographyOutcome};
use dreamd_core::undo_cycle::{self, UndoError, UndoPlan};
use dreamd_core::writer_lock::{WriterKind, WriterLock, WriterLockError};
use dreamd_core::{AgentRoot, LayoutError};
use dreamd_protocol::EventId;

/// Why a `dreamd undo-cycle` run failed.
#[derive(Debug)]
pub enum UndoCliError {
    /// No `.agent/` store found walking up from `cwd`. Exit 2.
    NotFound,
    /// The daemon is live; a rewrite underneath it would be lost.
    DaemonRunning,
    /// Another writer holds the project lock.
    WriterLock(WriterLockError),
    /// The plan or the write refused or failed.
    Undo(UndoError),
    /// The undo landed, and the index refresh failed.
    Index(String),
    /// Output failure.
    Io(std::io::Error),
}

impl From<std::io::Error> for UndoCliError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<UndoError> for UndoCliError {
    fn from(e: UndoError) -> Self {
        Self::Undo(e)
    }
}

impl std::fmt::Display for UndoCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no .agent/ directory found"),
            Self::DaemonRunning => write!(
                f,
                "the daemon is running. Stop `dreamd watch` (or `dreamd service`), then run \
                 this again. Nothing was changed"
            ),
            Self::WriterLock(e) => write!(f, "{e}. Stop it, then run this again"),
            Self::Undo(e) => write!(f, "{e}"),
            Self::Index(e) => write!(
                f,
                "the undo landed, but the index refresh failed ({e}). Run `dreamd doctor \
                 --repair` to rebuild the recall index"
            ),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for UndoCliError {}

#[cfg(unix)]
fn daemon_liveness(path: &Path) -> bool {
    dreamd_core::server::is_daemon_socket_live(path)
}

#[cfg(not(unix))]
fn daemon_liveness(path: &Path) -> bool {
    dreamd_core::daemon_client::tcp_daemon_is_live(path)
}

/// `dreamd undo-cycle` entry point.
///
/// stdout: `undone=<commit> lessons=<action>` (`would_undo=` under
/// `--dry-run`, `undone=none` when there is nothing to undo), one line per
/// non-empty id list (`pins_reverted:`, `restored:`, `kept_forgotten:`,
/// `changed_since:`), and `commit:` with the new commit or why none was made.
/// Must not be called from inside a Tokio runtime: the index refresh builds
/// its own.
#[allow(clippy::too_many_arguments)]
pub fn run(
    cwd: &Path,
    socket: Option<&Path>,
    rev: &str,
    dry_run: bool,
    now_sec: i64,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), UndoCliError> {
    let root = match AgentRoot::discover(cwd) {
        Ok(r) => r,
        Err(LayoutError::NotFound) => {
            writeln!(
                err,
                "dreamd: error — no .agent/ directory found. Run `dreamd init` first."
            )?;
            return Err(UndoCliError::NotFound);
        }
    };

    if dry_run {
        let plan = undo_cycle::plan(&root, rev)?;
        write_plan(out, "would_undo", &plan)?;
        writeln!(err, "dreamd: dry run; nothing written")?;
        return Ok(());
    }

    if let Some(sock) = socket {
        if daemon_liveness(sock) {
            return Err(UndoCliError::DaemonRunning);
        }
    }
    let lock = WriterLock::acquire(&root, WriterKind::Undo).map_err(UndoCliError::WriterLock)?;

    let plan = undo_cycle::plan(&root, rev)?;
    if plan.is_noop() {
        writeln!(out, "undone=none lessons={}", plan.lessons.as_str())?;
        writeln!(
            err,
            "dreamd: nothing to undo; this cycle's changes are already gone"
        )?;
        return Ok(());
    }

    // What the tracked files hold before the undo writes, as a cycle checks.
    let baseline = dreamd_core::daemon_state::read_daemon_state(&root)
        .ok()
        .and_then(|s| s.autobiography_baseline);
    let start =
        match autobiography::check_dirty_at_cycle_start(root.project_root(), baseline.as_ref()) {
            Ok(start) => Some(start),
            Err(e) => {
                writeln!(
                    err,
                    "dreamd: warning — git check failed ({e}); the undo makes no commit"
                )?;
                None
            }
        };

    undo_cycle::apply(&root, lock.ledger(), &plan, now_sec)?;

    if let Some(start) = &start {
        if let Err(e) = autobiography::record_baseline(&root, baseline.as_ref(), start) {
            writeln!(
                err,
                "dreamd: warning — could not record the git baseline: {e}"
            )?;
        }
    }

    let index_dir = root.dreamd_dir().join(dreamd_core::server::INDEX_DIR_NAME);
    let index_err = if index_dir.is_dir() {
        refresh_index(&root, &lock).err()
    } else {
        None
    };

    write_plan(out, "undone", &plan)?;
    match &start {
        Some(start) => match undo_cycle::commit(&root, &plan, start) {
            Ok(AutobiographyOutcome::Committed(oid)) => writeln!(out, "commit: {oid}")?,
            Ok(AutobiographyOutcome::Unchanged) => writeln!(out, "commit: none unchanged")?,
            Ok(AutobiographyOutcome::NoRepo) => writeln!(out, "commit: none no_repo")?,
            Ok(AutobiographyOutcome::Skipped(reason)) => {
                writeln!(out, "commit: none {}", reason.as_str())?;
                writeln!(
                    err,
                    "dreamd: {}",
                    autobiography::skip_message(reason.as_str(), reason.files())
                )?;
            }
            Err(e) => writeln!(err, "dreamd: warning — no git commit for the undo: {e}")?,
        },
        None => writeln!(out, "commit: none git_check_failed")?,
    }
    if !plan.restored.is_empty() {
        writeln!(
            err,
            "dreamd: restored events keep their age; the next dream cycle archives them again \
             unless they are pinned"
        )?;
    }
    writeln!(
        err,
        "dreamd: the next dream cycle can build the same lesson again from the same events; \
         `dreamd forget <event-id>` removes an event for good"
    )?;

    match index_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn write_plan(out: &mut impl Write, label: &str, plan: &UndoPlan) -> std::io::Result<()> {
    writeln!(
        out,
        "{label}={} lessons={}",
        &plan.cycle[..plan.cycle.len().min(12)],
        plan.lessons.as_str()
    )?;
    write_ids(out, "pins_reverted", &plan.pins_reverted)?;
    write_ids(out, "restored", &plan.restored)?;
    write_ids(out, "kept_forgotten", &plan.kept_forgotten)?;
    write_ids(out, "changed_since", &plan.changed_since)
}

fn write_ids(out: &mut impl Write, label: &str, ids: &[EventId]) -> std::io::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    write!(out, "{label}:")?;
    for id in ids {
        write!(out, " {}", id.as_str())?;
    }
    writeln!(out)
}

/// Open the index under the writer lock (its coverage pass adds restored
/// events and drops ids the log no longer holds), re-index the lesson layer,
/// and drain the writer.
fn refresh_index(root: &AgentRoot, lock: &WriterLock) -> Result<(), UndoCliError> {
    use dreamd_core::server::{TantivyIndexHandle, DEFAULT_COMMIT_CADENCE};

    let index_err = |e: dreamd_core::server::IndexError| UndoCliError::Index(e.to_string());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let handle =
            TantivyIndexHandle::open(root, lock, DEFAULT_COMMIT_CADENCE).map_err(index_err)?;
        let phase = handle.index_semantic_lessons(root.clone()).await;
        let drained = handle.shutdown().await;
        phase.map_err(index_err)?;
        drained.map_err(index_err)
    })
}

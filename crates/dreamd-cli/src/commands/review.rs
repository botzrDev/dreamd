//! `dreamd review`: the opt-in lesson review (DMD-129).
//!
//! `list` prints whether the review is on, its threshold, and each lesson
//! held for review now: its id, the label it reads, the label it was held
//! at, when, and its file under `.agent/held/`. Read only.
//!
//! `release <id> --reason <text>` promotes a held lesson into
//! `semantic/LESSONS.md` with a `released` line signed by the provenance
//! key: the endorsement for that exact body. It needs the key and writes
//! nothing without it. Then, like `dreamd undo-cycle`, it refreshes an
//! existing index, moves the git baseline so the next cycle does not read
//! the release as a hand edit of `LESSONS.md` (DRM-115), and commits
//! `LESSONS.md` as `dreamd: release lesson <id>` through the cycle commit's
//! gates.
//!
//! `reject <id> --reason <text>` removes the held file and records the
//! rejection, final for that body. It signs the line when the key loads.
//!
//! Both refuse while the daemon is live, take the project writer lock, and
//! write in one stage. Every refusal happens before anything is written.

use std::io::{self, Write};
use std::path::Path;

use dreamd_core::autobiography::{self, AutobiographyOutcome};
use dreamd_core::review::{self, ReviewError};
use dreamd_core::signing::ProvenanceKey;
use dreamd_core::writer_lock::{WriterKind, WriterLock, WriterLockError};
use dreamd_core::{AgentRoot, LayoutError};

#[derive(Debug)]
pub enum ReviewCliError {
    NotFound,
    /// The daemon is live; a write underneath it would be lost.
    DaemonRunning,
    /// Another writer holds the project lock.
    WriterLock(WriterLockError),
    /// `release` could not load the provenance key.
    Key(String),
    /// The decision refused or failed. Nothing was written.
    Review(ReviewError),
    /// The release landed, and the index refresh failed.
    Index(String),
    Io(io::Error),
}

impl From<ReviewError> for ReviewCliError {
    fn from(e: ReviewError) -> Self {
        Self::Review(e)
    }
}

impl From<io::Error> for ReviewCliError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl std::fmt::Display for ReviewCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no .agent/ found here or above; run `dreamd init` first"),
            Self::DaemonRunning => write!(
                f,
                "the daemon is running. Stop `dreamd watch` (or `dreamd service`), then run \
                 this again. Nothing was changed"
            ),
            Self::WriterLock(e) => write!(f, "{e}. Stop it, then run this again"),
            Self::Key(e) => write!(
                f,
                "releasing a lesson needs the provenance key, which signs the endorsement \
                 ({e}). Nothing was changed"
            ),
            Self::Review(e) => write!(f, "{e}"),
            Self::Index(e) => write!(
                f,
                "the release landed, but the index refresh failed ({e}). Run `dreamd doctor \
                 --repair` to rebuild the recall index"
            ),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

/// `dreamd review list`.
pub fn list(cwd: &Path, out: &mut dyn Write) -> Result<(), ReviewCliError> {
    let root = match AgentRoot::discover(cwd) {
        Ok(r) => r,
        Err(LayoutError::NotFound) => return Err(ReviewCliError::NotFound),
    };
    let trust = dreamd_core::config::load_config(root.project_root())
        .map(|c| c.trust)
        .unwrap_or_default();
    let state = dreamd_core::review::read_state(&root)?;
    writeln!(
        out,
        "review: {} review_min={} held={}",
        if trust.review_on() { "on" } else { "off" },
        trust.review_min.0.as_str(),
        state.open.len()
    )?;
    for held in state.open.values() {
        let file = dreamd_core::review::held_path(&root, &held.lesson_id);
        let file = file
            .strip_prefix(root.project_root())
            .unwrap_or(&file)
            .display()
            .to_string()
            .replace('\\', "/");
        writeln!(
            out,
            "held lesson={} label={} held_at={} review_min={} since={} cluster={} file={}",
            held.lesson_id,
            held.label.as_str(),
            held.held_label.as_str(),
            held.review_min.as_str(),
            held.at,
            held.cluster_key,
            file
        )?;
    }
    if state.open.is_empty() && !trust.review_on() {
        writeln!(
            out,
            "review: off; set trust.review = \"on\" in .agent/.dreamd/config.toml to hold lessons below trust.review_min"
        )?;
    }
    Ok(())
}

#[cfg(unix)]
fn daemon_liveness(path: &Path) -> bool {
    dreamd_core::server::is_daemon_socket_live(path)
}

#[cfg(not(unix))]
fn daemon_liveness(path: &Path) -> bool {
    dreamd_core::daemon_client::tcp_daemon_is_live(path)
}

/// Discover the store, refuse while a daemon is live, and take the lock.
fn open_locked(
    cwd: &Path,
    socket: Option<&Path>,
) -> Result<(AgentRoot, WriterLock), ReviewCliError> {
    let root = match AgentRoot::discover(cwd) {
        Ok(r) => r,
        Err(LayoutError::NotFound) => return Err(ReviewCliError::NotFound),
    };
    if let Some(sock) = socket {
        if daemon_liveness(sock) {
            return Err(ReviewCliError::DaemonRunning);
        }
    }
    let lock =
        WriterLock::acquire(&root, WriterKind::Review).map_err(ReviewCliError::WriterLock)?;
    Ok((root, lock))
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// `dreamd review release <id> --reason <text>`.
///
/// stdout: `released lesson=<id> body_sha256=<12 hex> label=<label>
/// key=<key id>`, then `commit: <oid>` or `commit: none <why>`.
pub fn release(
    cwd: &Path,
    socket: Option<&Path>,
    id: &str,
    reason: &str,
    now_sec: i64,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), ReviewCliError> {
    let (root, lock) = open_locked(cwd, socket)?;
    let key =
        ProvenanceKey::load_or_create_default().map_err(|e| ReviewCliError::Key(e.to_string()))?;

    // What the tracked files hold before the release writes, as a cycle
    // checks, so the baseline moves only for a file no person edited.
    let baseline = dreamd_core::daemon_state::read_daemon_state(&root)
        .ok()
        .and_then(|s| s.autobiography_baseline);
    let start =
        match autobiography::check_dirty_at_cycle_start(root.project_root(), baseline.as_ref()) {
            Ok(start) => Some(start),
            Err(e) => {
                writeln!(
                    err,
                    "dreamd: warning: git check failed ({e}); the release makes no commit"
                )?;
                None
            }
        };

    let decided = review::release(&root, lock.ledger(), &key, id, reason, now_sec)?;

    if let Some(start) = &start {
        if let Err(e) = autobiography::record_baseline(&root, baseline.as_ref(), start) {
            writeln!(
                err,
                "dreamd: warning: could not record the git baseline: {e}"
            )?;
        }
    }
    let index_dir = root.dreamd_dir().join(dreamd_core::server::INDEX_DIR_NAME);
    let index_err = if index_dir.is_dir() {
        refresh_index(&root, &lock).err()
    } else {
        None
    };

    writeln!(
        out,
        "released lesson={} body_sha256={} label={} key={}",
        decided.lesson_id,
        short(&decided.body_sha256),
        decided.label.as_str(),
        decided.key_id.as_deref().unwrap_or("none"),
    )?;
    match &start {
        Some(start) => {
            let subject = format!("dreamd: release lesson {}", decided.lesson_id);
            match autobiography::commit_tracked(&root, start, || subject) {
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
                Err(e) => writeln!(err, "dreamd: warning: no git commit for the release: {e}")?,
            }
        }
        None => writeln!(out, "commit: none git_check_failed")?,
    }
    writeln!(
        err,
        "dreamd: the endorsement covers this exact body; if a later cycle writes a different \
         body for this lesson, it is held for review again"
    )?;
    match index_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// `dreamd review reject <id> --reason <text>`.
///
/// stdout: `rejected lesson=<id> body_sha256=<12 hex> label=<label>
/// key=<key id|none>`.
pub fn reject(
    cwd: &Path,
    socket: Option<&Path>,
    id: &str,
    reason: &str,
    now_sec: i64,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), ReviewCliError> {
    let (root, lock) = open_locked(cwd, socket)?;
    let key = match ProvenanceKey::load_or_create_default() {
        Ok(key) => Some(key),
        Err(e) => {
            writeln!(
                err,
                "dreamd: warning: could not load the provenance key ({e}); the rejection is \
                 recorded unsigned"
            )?;
            None
        }
    };
    let decided = review::reject(&root, lock.ledger(), key.as_ref(), id, reason, now_sec)?;
    writeln!(
        out,
        "rejected lesson={} body_sha256={} label={} key={}",
        decided.lesson_id,
        short(&decided.body_sha256),
        decided.label.as_str(),
        decided.key_id.as_deref().unwrap_or("none"),
    )?;
    writeln!(
        err,
        "dreamd: rejected for this exact body; a later cycle neither promotes nor holds it again"
    )?;
    Ok(())
}

/// Open the index under the writer lock, re-index the lesson layer, and
/// drain the writer, as `dreamd undo-cycle` does.
fn refresh_index(root: &AgentRoot, lock: &WriterLock) -> Result<(), ReviewCliError> {
    use dreamd_core::server::{TantivyIndexHandle, DEFAULT_COMMIT_CADENCE};

    let index_err = |e: dreamd_core::server::IndexError| ReviewCliError::Index(e.to_string());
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

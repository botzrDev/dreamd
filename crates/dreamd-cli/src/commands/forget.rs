//! `dreamd forget <id> [--dry-run | --proof <path>]` — remove one episodic
//! event, the lesson state built from it, and the copies of it dreamd keeps
//! (BZR-151).
//!
//! The removal is [`dreamd_core::forget::cascade`] (BZR-158). It also clears
//! the decay archive, the migrate backup and every memory branch object that
//! holds the event. This module adds the daemon guard, the index refresh and
//! merge, the git history count, and the receipt file.
//!
//! **Daemon-coexistence guard:** a live daemon holds an append fd on the JSONL
//! and the Tantivy writer lock. The cascade replaces the log by rename, so the
//! command refuses while the daemon probes live, with the same probe as
//! `dreamd archive`, and then takes the project writer lock, which refuses
//! every other writer (an in-process `dreamd mcp`, a daemon the probe cannot
//! see). `--dry-run` writes nothing, does not probe and takes no lock. Its
//! stdout says `would_remove=`, never `removed=`.
//!
//! **Index:** after a forget that cleared anything, when `.agent/.dreamd/index`
//! already exists, the command opens it, prunes this one event id and
//! re-indexes the lesson layer, then merges every segment that holds a
//! deleted document so the event's text leaves the segment files. An absent
//! index directory is left absent. The refresh runs on Windows too.
//!
//! **Git:** the command never rewrites git history. It counts the commits
//! whose dreamd files hold the id, prints the first and last, and prints a
//! `git filter-repo` command the user can run.
//!
//! **Rescan:** after the index pass, the command reads every file under
//! `.agent/` and every stored index document, deleted ones included, for the
//! event id and the event's text, whole or in part
//! ([`dreamd_core::verify::rescan`]). It prints
//! `verified: complete_in_store` when nothing holds either (the ledger keeps
//! the id by design), or `verified: partial` and one `still_present:` line
//! per file that does, and exits 3. Git history and the places in
//! [`dreamd_core::verify::NOT_CHECKED`] are outside that check and listed on
//! a `not_checked:` line.
//!
//! **Receipt:** `--proof <path>` writes a `forget-receipt/1.2` file
//! ([`dreamd_core::forget::render_receipt`]), which lists what was cleared,
//! where copies remain, and what the rescan found. It is signed with the
//! user's provenance key, `~/.agent/provenance_key.json` (DMD-38); if the key
//! cannot be read or created it is written unsigned, with a warning. It is
//! not the membership proof in `docs/provenance.md`.

use std::io::Write;
use std::path::Path;

use dreamd_core::copies::{self, DaemonLogHit, GitScan};
use dreamd_core::forget::{
    self, ForgetError, ForgetOutcome, ForgetReport, IndexOutcome, LessonEffect, Place, Remaining,
};
use dreamd_core::verify::{self, Status, Verification};
use dreamd_core::writer_lock::{WriterKind, WriterLock, WriterLockError};
use dreamd_core::{AgentRoot, LayoutError};
use dreamd_protocol::EventId;

/// Why a `dreamd forget` run failed.
#[derive(Debug)]
pub enum ForgetCliError {
    /// No `.agent/` store found walking up from `cwd`.
    NotFound,
    /// The positional argument is not an `evt_` event id.
    BadId(String),
    /// The daemon is live; a rewrite underneath it would be lost.
    DaemonRunning,
    /// The project writer lock is held by another writer, or recovery under
    /// it failed.
    WriterLock(WriterLockError),
    /// `state.json` says a dream cycle is in progress.
    InProgress,
    /// Any other cascade failure.
    Forget(ForgetError),
    /// The JSONL removal landed but the index refresh failed.
    Index(String),
    /// The forget ran, and the rescan found a file under `.agent/` that still
    /// holds the event id or text, or could not read one. Exit code 3.
    Partial,
    /// Output sink or receipt write failure.
    Io(std::io::Error),
}

impl From<std::io::Error> for ForgetCliError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<ForgetError> for ForgetCliError {
    fn from(e: ForgetError) -> Self {
        match e {
            ForgetError::InProgress => Self::InProgress,
            other => Self::Forget(other),
        }
    }
}

impl std::fmt::Display for ForgetCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no .agent/ directory found"),
            Self::BadId(id) => write!(f, "{id:?} is not an event id"),
            Self::DaemonRunning => write!(f, "daemon is running; stop it first"),
            Self::WriterLock(e) => write!(f, "{e}"),
            Self::InProgress => write!(f, "dream cycle already in progress"),
            Self::Forget(e) => write!(f, "{e}"),
            Self::Index(e) => write!(f, "index: {e}"),
            Self::Partial => write!(
                f,
                "the rescan found copies of the event under .agent/; see the still_present lines"
            ),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ForgetCliError {}

/// Daemon liveness probe for the resolved socket path. Mirrors
/// `commands::archive::daemon_liveness`.
#[cfg(unix)]
fn daemon_liveness(path: &Path) -> bool {
    dreamd_core::server::is_daemon_socket_live(path)
}

/// Non-Unix probe (AILAB-192): `path` is `~/.agent/server.json`; a bounded TCP
/// connect to the published loopback address. Mirrors
/// `commands::archive::daemon_liveness`.
#[cfg(not(unix))]
fn daemon_liveness(path: &Path) -> bool {
    dreamd_core::daemon_client::tcp_daemon_is_live(path)
}

/// `dreamd forget` entry point.
///
/// `socket` is the resolved daemon address path (UDS on Unix,
/// `~/.agent/server.json` off it; `None` means "no daemon"). `daemon_log` is
/// the log the daemon on that address writes; it and its `.1` are read for the
/// id and never edited (DMD-110). `home` only shortens the log's name in the
/// output to `~/…`. `now_sec` is the
/// caller's clock, passed to the cascade. Must not be called from inside a
/// Tokio runtime: the index refresh builds its own current-thread runtime.
///
/// stdout: line 1 is `removed=<bool> lesson=<effect>[ proof=<path>]`; then a
/// `cleared:` line naming the places cleared, one `remaining:` line per
/// place a copy is still kept, the `verified:` line, one `still_present:`
/// line per file the rescan found holding the event, and the `not_checked:`
/// line. stderr carries the git history note and the rewrite command.
///
/// A well-formed id found nowhere prints `removed=false` and returns `Ok`.
/// A failed index refresh or receipt write is returned after the result
/// lines; the removal is not rolled back. Otherwise a rescan that found a
/// copy returns [`ForgetCliError::Partial`].
#[allow(clippy::too_many_arguments)]
pub fn run(
    cwd: &Path,
    socket: Option<&Path>,
    daemon_log: Option<&Path>,
    home: Option<&Path>,
    id: &str,
    dry_run: bool,
    proof: Option<&Path>,
    now_sec: i64,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), ForgetCliError> {
    if id.starts_with("obs_") {
        return run_observation(cwd, id, dry_run, proof, out, err);
    }
    let Ok(event_id) = EventId::parse(id) else {
        writeln!(err, "dreamd: error — {id:?} is not an event id")?;
        return Err(ForgetCliError::BadId(id.to_string()));
    };

    let root = match AgentRoot::discover(cwd) {
        Ok(r) => r,
        Err(LayoutError::NotFound) => {
            writeln!(
                err,
                "dreamd: error — no .agent/ directory found. Run `dreamd init` first."
            )?;
            return Err(ForgetCliError::NotFound);
        }
    };
    let index_present = root
        .dreamd_dir()
        .join(dreamd_core::server::INDEX_DIR_NAME)
        .is_dir();
    let log_hits = || {
        daemon_log
            .map(|log| copies::daemon_log(log, home, &event_id))
            .unwrap_or_default()
    };

    if dry_run {
        let report = forget::preview(&root, &event_id)?;
        let git = copies::git_history(&root, &event_id);
        let index = if index_present && !report.cleared.is_empty() {
            IndexOutcome::Cleared
        } else {
            IndexOutcome::Absent
        };
        let mut outcome = ForgetOutcome::new(&root, &report, index, &git);
        let logs = log_hits();
        outcome.push_daemon_log(&logs);
        writeln!(
            out,
            "would_remove={} lesson={}",
            report.removed,
            report.lesson.as_str()
        )?;
        write_places(out, "would_clear", &outcome)?;
        for path in touched_paths(&root, &report, index_present) {
            writeln!(out, "would_touch: {path}")?;
        }
        write_remaining(out, &outcome.remaining)?;
        write_git_note(err, &event_id, &git)?;
        write_log_note(err, &event_id, &logs)?;
        writeln!(err, "dreamd: dry run; nothing written")?;
        return Ok(());
    }

    // Refuse while a live daemon holds the log: the cascade's rename would drop
    // any append the daemon makes between the cascade's read and that rename.
    if let Some(sock) = socket {
        if daemon_liveness(sock) {
            return Err(ForgetCliError::DaemonRunning);
        }
    }
    // Held through the cascade, the index refresh and the receipt.
    let lock =
        WriterLock::acquire(&root, WriterKind::Forget).map_err(ForgetCliError::WriterLock)?;

    // Held in memory only, for the rescan. Never printed or written.
    let content = verify::capture(&root, &event_id);
    let report = forget::cascade(&root, lock.ledger(), &event_id, now_sec)?;
    let git = copies::git_history(&root, &event_id);
    let logs = log_hits();
    if report.cleared.is_empty() {
        let mut outcome = ForgetOutcome::new(&root, &report, IndexOutcome::Absent, &git);
        outcome.push_daemon_log(&logs);
        writeln!(out, "removed=false lesson={}", report.lesson.as_str())?;
        write_remaining(out, &outcome.remaining)?;
        write_git_note(err, &event_id, &git)?;
        write_log_note(err, &event_id, &logs)?;
        return Ok(());
    }

    let (index, index_err) = if index_present {
        clear_index(&root, &lock, &event_id, err)?
    } else {
        (IndexOutcome::Absent, None)
    };
    let mut outcome = ForgetOutcome::new(&root, &report, index, &git);
    outcome.push_daemon_log(&logs);
    // After the commit, the index merge and every writer's shutdown.
    let verification = verify::rescan(&root, &event_id, content.as_deref());
    drop(content);

    // DMD-143: every forget that cleared anything renders and signs the
    // receipt, writes it if `--proof` asked, and appends a signed removal
    // record holding the receipt's hash, then a stored root that covers it.
    let mut proof_err = None;
    let mut proof_written = None;
    match render_receipt(&root, &event_id, &report, &outcome, &verification) {
        Ok((text, ledger_root)) => {
            if let Some(path) = proof {
                match dreamd_core::io::write_atomic(path, text.as_bytes()) {
                    Ok(()) => proof_written = Some(path),
                    Err(e) => proof_err = Some(ForgetCliError::Io(e)),
                }
            }
            // DMD-251: the forgotten event's label is the cap a lesson that
            // used it reads, marked stale, until the next cycle.
            let cap = dreamd_core::labels::label_of(&root, event_id.as_str());
            if let Err(e) = record_removal(&lock, now_sec, &event_id, &ledger_root, &text, cap) {
                proof_err.get_or_insert(e);
            }
        }
        Err(e) => proof_err = Some(e),
    }

    write!(
        out,
        "removed={} lesson={}",
        report.removed,
        report.lesson.as_str()
    )?;
    if let Some(path) = proof_written {
        write!(out, " proof={}", path.display())?;
    }
    writeln!(out)?;
    write_places(out, "cleared", &outcome)?;
    write_remaining(out, &outcome.remaining)?;
    write_verification(out, &verification)?;
    write_git_note(err, &event_id, &git)?;
    write_log_note(err, &event_id, &logs)?;

    match (index_err, proof_err) {
        (Some(e), _) | (None, Some(e)) => Err(e),
        (None, None) if verification.status == Status::Partial => Err(ForgetCliError::Partial),
        (None, None) => Ok(()),
    }
}

/// `verified: <status> files=<n> index_documents=<n|none> text=<check>`, one
/// `still_present: <area> <path> match=<match>` line per finding, and the
/// `not_checked:` line.
fn write_verification(out: &mut impl Write, v: &Verification) -> std::io::Result<()> {
    let docs = v
        .index_documents_read
        .map_or_else(|| "none".to_string(), |n| n.to_string());
    writeln!(
        out,
        "verified: {} files={} index_documents={docs} text={}",
        v.status.as_str(),
        v.files_read,
        v.text.as_str()
    )?;
    for f in &v.still_present {
        writeln!(
            out,
            "still_present: {} {} match={}",
            f.area.as_str(),
            f.path,
            f.matched.as_str()
        )?;
    }
    writeln!(out, "not_checked: {}", verify::NOT_CHECKED.join(" "))
}

/// `<label>: <place> <place> …`, or nothing when no place is listed.
fn write_places(out: &mut impl Write, label: &str, outcome: &ForgetOutcome) -> std::io::Result<()> {
    if outcome.cleared.is_empty() {
        return Ok(());
    }
    write!(out, "{label}:")?;
    for place in &outcome.cleared {
        write!(out, " {}", place.as_str())?;
    }
    writeln!(out)
}

/// One `remaining: <place> …` line per place a copy is still kept.
fn write_remaining(out: &mut impl Write, remaining: &[Remaining]) -> std::io::Result<()> {
    for r in remaining {
        match r {
            Remaining::GitHistory {
                commits,
                first,
                last,
                paths,
            } => writeln!(
                out,
                "remaining: git_history commits={commits} first={first} last={last} paths={}",
                paths.join(",")
            )?,
            Remaining::GitUnchecked { unchecked } => writeln!(
                out,
                "remaining: git_history unchecked (could not read the repository: {unchecked})"
            )?,
            Remaining::GitCommitMessage {
                commits,
                first,
                last,
            } => writeln!(
                out,
                "remaining: git_commit_message commits={commits} first={first} last={last}"
            )?,
            Remaining::GitReflog { commits, paths } => writeln!(
                out,
                "remaining: git_reflog commits={commits} paths={}",
                paths.join(",")
            )?,
            Remaining::BranchObject {
                object,
                refs,
                head,
                reason,
            } => {
                write!(out, "remaining: branch_object {object} reason={reason}")?;
                if !refs.is_empty() {
                    write!(out, " refs={}", refs.join(","))?;
                }
                if *head {
                    write!(out, " head")?;
                }
                writeln!(out)?
            }
            Remaining::DecayArchive { file } => writeln!(out, "remaining: decay_archive {file}")?,
            Remaining::MigrateBackup { file } => writeln!(out, "remaining: migrate_backup {file}")?,
            Remaining::Index { reason } => writeln!(out, "remaining: index reason={reason}")?,
            Remaining::DaemonLog { file, lines } => {
                writeln!(out, "remaining: daemon_log {file} lines={lines}")?
            }
            Remaining::DaemonLogUnchecked { file, unchecked } => writeln!(
                out,
                "remaining: daemon_log {file} unchecked (could not read the file: {unchecked})"
            )?,
        }
    }
    Ok(())
}

/// When git history holds the id: how many commits, and the command that
/// would rewrite them, with what a rewrite does not reach. dreamd runs none
/// of it.
fn write_git_note(err: &mut impl Write, id: &EventId, git: &GitScan) -> std::io::Result<()> {
    let GitScan::Scanned(history) = git else {
        return Ok(());
    };
    if history.commits == 0 && history.message_commits == 0 && history.reflog_commits == 0 {
        return Ok(());
    }
    let short = |s: &Option<String>| {
        s.as_deref()
            .unwrap_or("")
            .chars()
            .take(12)
            .collect::<String>()
    };
    let reachable = match history.commits {
        0 => None,
        1 => Some(format!("commit {}", short(&history.first))),
        n => Some(format!(
            "{n} commits, from {} to {}",
            short(&history.first),
            short(&history.last)
        )),
    };
    let messages = match history.message_commits {
        0 => None,
        1 => Some(format!(
            "the message of commit {}",
            short(&history.message_first)
        )),
        n => Some(format!(
            "the messages of {n} commits, from {} to {}",
            short(&history.message_first),
            short(&history.message_last)
        )),
    };
    let reflog = match history.reflog_commits {
        0 => None,
        1 => Some("1 commit only a reflog reaches".to_string()),
        n => Some(format!("{n} commits only a reflog reaches")),
    };
    let places: Vec<String> = [reachable, messages, reflog]
        .into_iter()
        .flatten()
        .collect();
    let range = match places.as_slice() {
        [] => return Ok(()),
        [one] => one.clone(),
        [init @ .., last] => format!("{}, and in {last}", init.join(", in ")),
    };
    writeln!(
        err,
        "dreamd: git history still holds {id} in {range}. dreamd does not rewrite git history."
    )?;
    if history.commits == 0 && history.message_commits == 0 {
        // Only reflog entries reach it: no commit to rewrite, only entries to
        // expire and objects to prune.
        writeln!(
            err,
            "dreamd: no branch, tag or HEAD reaches those commits. To remove them, run this in {}:",
            history.workdir.display()
        )?;
        writeln!(err, "  {}", copies::REFLOG_PRUNE_COMMAND)?;
        writeln!(
            err,
            "dreamd: that drops every reflog entry of every ref, older stash entries included, and \
             deletes every object nothing else names. It cannot be undone."
        )?;
    } else {
        writeln!(
            err,
            "dreamd: to remove it, commit or stash your changes, then run this in {}:",
            history.workdir.display()
        )?;
        writeln!(err, "  {}", copies::rewrite_command(id))?;
        writeln!(
            err,
            "dreamd: that needs git-filter-repo (a separate install). It rewrites every commit id on every \
             branch, ends with `git reset --hard`, and refuses a repository that is not a fresh clone \
             unless you add --force. It removes the `origin` remote and drops commits it leaves empty."
        )?;
        writeln!(
            err,
            "dreamd: it reads every file, not only .agent/: any file that starts with `---` and \
             `last_updated:` and holds the id is emptied whole, and any line holding `\"id\":\"{id}\"` \
             is dropped. An emptied LESSONS.md loses every lesson it held, not only the one built from \
             this event."
        )?;
        writeln!(
            err,
            "dreamd: it also takes the id off the cited: and pinned: lines of every commit message. \
             A message line you wrote that names the id is left as it is."
        )?;
        if history.reflog_commits > 0 {
            writeln!(
                err,
                "dreamd: it also ends by expiring every reflog and pruning old objects, which removes \
                 the commits only a reflog reaches."
            )?;
        }
    }
    writeln!(
        err,
        "dreamd: clones, forks and remotes keep their copies until each one rewrites too, and \
         pushing the rewrite needs --force. Hosted copies (pull requests, caches) can keep it longer."
    )?;
    Ok(())
}

/// When a daemon log holds the id: which files, and how a user can remove the
/// lines. dreamd edits none of them (DMD-110).
fn write_log_note(
    err: &mut impl Write,
    id: &EventId,
    logs: &[DaemonLogHit],
) -> std::io::Result<()> {
    let held: Vec<&str> = logs
        .iter()
        .filter(|h| h.unreadable.is_none())
        .map(|h| h.file.as_str())
        .collect();
    if held.is_empty() {
        return Ok(());
    }
    writeln!(
        err,
        "dreamd: the daemon log still holds {id} in {}. dreamd does not edit the log: \
         every project the daemon serves writes to it.",
        held.join(" and ")
    )?;
    writeln!(
        err,
        "dreamd: to remove it, stop the daemon, then delete those lines or the file. \
         The daemon starts a new log when it next runs."
    )
}

/// The paths a forget writes, relative to the project root, for `--dry-run`.
fn touched_paths(root: &AgentRoot, report: &ForgetReport, index_present: bool) -> Vec<String> {
    let rel = |p: &Path| {
        p.strip_prefix(root.project_root())
            .unwrap_or(p)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/")
    };
    let mut paths = Vec::new();
    // `removed` also covers an archived event (DMD-10); the live files are
    // touched only when the live log held it.
    if report.cleared.contains(&Place::LiveLog) {
        paths.push(rel(&root.episodic_jsonl()));
        if report.lesson != LessonEffect::Untouched {
            paths.push(rel(&root.lessons_md()));
        }
        paths.push(rel(&root.semantic_dir().join("recurrence_counts.json")));
    }
    for file in &report.copies.files {
        paths.push(rel(&file.path));
    }
    for obj in &report.copies.objects {
        if report.left.objects.iter().any(|left| left.id == obj.id) {
            continue;
        }
        paths.push(rel(&root.branches_objects_dir().join(&obj.id)));
        for name in &obj.refs {
            paths.push(rel(&root.branches_refs_dir().join(name)));
        }
        if obj.head {
            paths.push(rel(&root
                .branches_dir()
                .join(dreamd_core::snapshot::HEAD_FILE)));
        }
    }
    if index_present && !report.cleared.is_empty() {
        paths.push(format!(
            "{}/",
            rel(&root.dreamd_dir().join(dreamd_core::server::INDEX_DIR_NAME))
        ));
    }
    paths
}

/// Recompute the ledger root and render the `forget-receipt/1.2` file,
/// signed with the provenance key when it can be loaded or created (DMD-38).
/// Returns the receipt's text and the root it names.
fn render_receipt(
    root: &AgentRoot,
    event_id: &EventId,
    report: &ForgetReport,
    outcome: &ForgetOutcome,
    verification: &Verification,
) -> Result<(String, String), ForgetCliError> {
    let provenance = dreamd_core::provenance::verify(root)
        .map_err(|e| ForgetCliError::Io(std::io::Error::other(e.to_string())))?;
    let key = match dreamd_core::signing::ProvenanceKey::load_or_create_default() {
        Ok(key) => Some(key),
        Err(e) => {
            tracing::warn!(error = %e, "could not load the provenance key; the receipt is not signed");
            None
        }
    };
    let text = forget::render_receipt(
        event_id,
        report,
        outcome,
        verification,
        &provenance,
        key.as_ref(),
    );
    Ok((text, provenance.root))
}

/// Append the signed removal record for this forget (DMD-143), with the
/// event's trust label `cap` (DMD-251), then store a root that covers it.
fn record_removal(
    lock: &WriterLock,
    now_sec: i64,
    event_id: &EventId,
    ledger_root: &str,
    receipt: &str,
    cap: dreamd_core::labels::Label,
) -> Result<(), ForgetCliError> {
    let receipt_sha256 = dreamd_core::provenance::sha256_hex(receipt.as_bytes());
    let io = |e: dreamd_core::provenance::ProvenanceError| {
        ForgetCliError::Io(std::io::Error::other(e.to_string()))
    };
    let ledger = lock.ledger();
    ledger
        .record_removal(
            now_sec,
            event_id.as_str(),
            ledger_root,
            &receipt_sha256,
            cap,
        )
        .map_err(io)?;
    ledger.record_root(now_sec).map_err(io)
}

/// Refresh the index, then merge away the deleted documents' bytes. A failed
/// refresh is an error; a failed merge is a warning on `err` and a
/// `remaining: index` line, because the event no longer appears in recall
/// either way.
fn clear_index(
    root: &AgentRoot,
    lock: &WriterLock,
    event_id: &EventId,
    err: &mut impl Write,
) -> Result<(IndexOutcome, Option<ForgetCliError>), ForgetCliError> {
    if let Err(e) = refresh_index(root, lock, event_id) {
        return Ok((IndexOutcome::RefreshFailed, Some(e)));
    }
    let outcome = match dreamd_core::server::compact_deletes(root, lock) {
        Ok(c) if c.is_clean() => IndexOutcome::Cleared,
        Ok(c) if c.segments_with_deletes > 0 => IndexOutcome::MergePending,
        Ok(_) => IndexOutcome::FilesNotRemoved,
        Err(e) => {
            writeln!(err, "dreamd: warning — index merge failed: {e}")?;
            IndexOutcome::MergePending
        }
    };
    Ok((outcome, None))
}

/// Prune the forgotten event from an existing index and re-index the lesson
/// layer through a `TantivyIndexHandle` opened under the writer lock.
fn refresh_index(
    root: &AgentRoot,
    lock: &WriterLock,
    event_id: &EventId,
) -> Result<(), ForgetCliError> {
    use dreamd_core::server::{TantivyIndexHandle, DEFAULT_COMMIT_CADENCE};

    let index_err = |e: dreamd_core::server::IndexError| ForgetCliError::Index(e.to_string());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let handle =
            TantivyIndexHandle::open(root, lock, DEFAULT_COMMIT_CADENCE).map_err(index_err)?;
        let phases = async {
            handle.prune_decayed_events(vec![event_id.clone()]).await?;
            handle.index_semantic_lessons(root.clone()).await
        }
        .await;
        // Drain the writer even when a phase failed, so the runtime can drop.
        let drained = handle.shutdown().await;
        phases.map_err(index_err)?;
        drained.map_err(index_err)
    })
}

/// `dreamd forget obs_<ULID>` (DMD-101): remove a captured observation's
/// record, and its blob unless another record names the same bytes.
///
/// stdout: `removed=<bool> blob=<deleted|kept_shared|missing>` (dry run:
/// `would_remove=` and the blob's fate), then `not_checked:`, the places
/// outside the store this command never reads. The store has its own lock,
/// so a live daemon need not stop. Observations are never in the project
/// index, the ledger or git (`.agent/captures/` is gitignored), so there is
/// nothing to prune there; exact recall builds its observation index from
/// the store and sees the removal on the next query. `--proof` is refused:
/// the receipt format covers events only.
fn run_observation(
    cwd: &Path,
    id: &str,
    dry_run: bool,
    proof: Option<&Path>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), ForgetCliError> {
    let ulid = &id["obs_".len()..];
    let crockford = |c: char| "0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(c);
    if ulid.len() != 26 || !ulid.chars().all(crockford) || !ulid.starts_with(|c| c <= '7') {
        writeln!(err, "dreamd: error — {id:?} is not an observation id")?;
        return Err(ForgetCliError::BadId(id.to_string()));
    }
    if proof.is_some() {
        writeln!(
            err,
            "dreamd: error — --proof writes a receipt for an event; it does not cover a captured observation yet"
        )?;
        return Err(ForgetCliError::BadId(id.to_string()));
    }
    let root = match AgentRoot::discover(cwd) {
        Ok(r) => r,
        Err(LayoutError::NotFound) => {
            writeln!(
                err,
                "dreamd: error — no .agent/ directory found. Run `dreamd init` first."
            )?;
            return Err(ForgetCliError::NotFound);
        }
    };
    let result = dreamd_core::captures::forget(&root, id, dry_run)?;
    let verb = if dry_run { "would_remove" } else { "removed" };
    match result.blob {
        Some(fate) => writeln!(out, "{verb}={} blob={}", result.removed, fate.as_str())?,
        None => writeln!(out, "{verb}={}", result.removed)?,
    }
    writeln!(
        out,
        "not_checked: other_clones backups exported_bundles mcp_client_transcripts"
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use dreamd_core::episodic::{self, rewrite_atomic};
    use dreamd_protocol::AgentLearning;
    use std::fs;
    use std::path::PathBuf;

    // 2025-07-03Z; event timestamps match so nothing is aged.
    const NOW_SEC: i64 = 1_751_500_800;

    /// The stderr note for a git scan with `commits` reachable and `reflog`
    /// reflog-only commits holding the id.
    fn git_note(commits: usize, reflog: usize) -> String {
        git_note_with_messages(commits, 0, reflog)
    }

    /// The same, with `messages` reachable commits whose message names the id.
    fn git_note_with_messages(commits: usize, messages: usize, reflog: usize) -> String {
        let history = copies::GitHistory {
            commits,
            first: (commits > 0).then(|| "a".repeat(40)),
            last: (commits > 0).then(|| "b".repeat(40)),
            message_commits: messages,
            message_first: (messages > 0).then(|| "c".repeat(40)),
            message_last: (messages > 0).then(|| "d".repeat(40)),
            reflog_commits: reflog,
            workdir: PathBuf::from("/p"),
            ..copies::GitHistory::default()
        };
        let mut err = Vec::new();
        let id = EventId::parse(&evt_id('A')).unwrap();
        write_git_note(&mut err, &id, &GitScan::Scanned(history)).unwrap();
        String::from_utf8(err).unwrap()
    }

    #[test]
    fn git_note_names_reflog_commits_and_the_command_that_clears_them() {
        assert_eq!(git_note(0, 0), "");

        let both = git_note(2, 3);
        assert!(
            both.contains(&format!(
                "in 2 commits, from {} to {}, and in 3 commits only a reflog reaches.",
                "a".repeat(12),
                "b".repeat(12)
            )),
            "{both}"
        );
        assert!(both.contains("git filter-repo"), "{both}");
        assert!(
            both.contains("removes the commits only a reflog reaches"),
            "{both}"
        );
        assert!(!both.contains(copies::REFLOG_PRUNE_COMMAND), "{both}");

        let reachable = git_note(1, 0);
        assert!(reachable.contains("git filter-repo"), "{reachable}");
        assert!(reachable.contains("not only .agent/"), "{reachable}");
        assert!(
            reachable.contains("loses every lesson it held"),
            "{reachable}"
        );
        assert!(
            reachable.contains("removes the `origin` remote"),
            "{reachable}"
        );
        assert!(
            reachable.contains("drops commits it leaves empty"),
            "{reachable}"
        );
        assert!(!reachable.contains("reflog"), "{reachable}");

        let reflog_only = git_note(0, 1);
        assert!(
            reflog_only.contains("in 1 commit only a reflog reaches."),
            "{reflog_only}"
        );
        assert!(
            reflog_only.contains(copies::REFLOG_PRUNE_COMMAND),
            "{reflog_only}"
        );
        assert!(
            reflog_only.contains("It cannot be undone."),
            "{reflog_only}"
        );
        assert!(!reflog_only.contains("git filter-repo"), "{reflog_only}");
        assert!(!reflog_only.contains("not only .agent/"), "{reflog_only}");
    }

    /// DMD-108: commits whose message alone names the id get the rewrite
    /// command, which now also rewrites messages.
    #[test]
    fn git_note_names_commit_messages_and_the_rewrite_that_clears_them() {
        let only = git_note_with_messages(0, 1, 0);
        assert!(
            only.contains(&format!("in the message of commit {}.", "c".repeat(12))),
            "{only}"
        );
        assert!(only.contains("git filter-repo"), "{only}");
        assert!(only.contains("--message-callback"), "{only}");
        assert!(only.contains("cited: and pinned: lines"), "{only}");
        assert!(!only.contains(copies::REFLOG_PRUNE_COMMAND), "{only}");

        let all = git_note_with_messages(2, 3, 1);
        assert!(
            all.contains(&format!(
                "in 2 commits, from {} to {}, in the messages of 3 commits, from {} to {}, \
                 and in 1 commit only a reflog reaches.",
                "a".repeat(12),
                "b".repeat(12),
                "c".repeat(12),
                "d".repeat(12)
            )),
            "{all}"
        );
    }

    fn evt_id(suffix: char) -> String {
        format!("evt_01ARZ3NDEKTSV4RRFFQ69G5FA{suffix}")
    }

    fn learning(suffix: char, content: &str) -> AgentLearning {
        AgentLearning {
            x_source: None,
            schema_version: "1.0.0".to_string(),
            id: EventId::parse(&evt_id(suffix)).unwrap(),
            timestamp: DateTime::<Utc>::from_timestamp(NOW_SEC, 0).unwrap(),
            pain: 6.0,
            importance: 7.0,
            pinned: false,
            skill_action: "rust::forget".to_string(),
            source_harness: "test-harness".to_string(),
            content: content.to_string(),
        }
    }

    fn seed(records: &[AgentLearning]) -> (tempfile::TempDir, AgentRoot, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(tmp.path());
        let jsonl = root.episodic_jsonl();
        fs::create_dir_all(jsonl.parent().unwrap()).unwrap();
        let bytes: String = records
            .iter()
            .map(|r| format!("{}\n", serde_json::to_string(r).unwrap()))
            .collect();
        rewrite_atomic(&jsonl, bytes.as_bytes()).unwrap();
        (tmp, root, jsonl)
    }

    fn ids(jsonl: &Path) -> Vec<String> {
        episodic::read_all(jsonl)
            .unwrap()
            .into_iter()
            .map(|e| e.id.to_string())
            .collect()
    }

    fn run_capture(
        cwd: &Path,
        socket: Option<&Path>,
        id: &str,
        dry_run: bool,
        proof: Option<&Path>,
    ) -> (Result<(), ForgetCliError>, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let r = run(
            cwd, socket, None, None, id, dry_run, proof, NOW_SEC, &mut out, &mut err,
        );
        (
            r,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn display_names_bad_id_and_daemon() {
        assert_eq!(
            ForgetCliError::DaemonRunning.to_string(),
            "daemon is running; stop it first"
        );
        let bad = ForgetCliError::BadId("nope".to_string()).to_string();
        assert!(
            bad.contains("nope") && bad.contains("not an event id"),
            "{bad}"
        );
    }

    #[test]
    fn unparseable_id_is_bad_id() {
        let (tmp, _root, _jsonl) = seed(&[learning('A', "alpha")]);
        let (r, out, err) = run_capture(tmp.path(), None, "evt_nope", false, None);
        assert!(matches!(r, Err(ForgetCliError::BadId(_))));
        assert!(out.is_empty());
        assert!(err.contains("not an event id"), "{err}");
    }

    #[test]
    fn dry_run_prints_preview_and_writes_nothing() {
        let (tmp, root, jsonl) = seed(&[learning('A', "alpha"), learning('B', "beta")]);
        let before = fs::read(&jsonl).unwrap();

        let (r, out, err) = run_capture(tmp.path(), None, &evt_id('A'), true, None);

        r.unwrap();
        assert_eq!(
            out,
            "would_remove=true lesson=untouched\n\
             would_clear: live_log recurrence_sidecar\n\
             would_touch: .agent/episodic/AGENT_LEARNINGS.jsonl\n\
             would_touch: .agent/semantic/recurrence_counts.json\n"
        );
        assert!(
            !out.contains("removed="),
            "dry-run must not say the event was removed: {out}"
        );
        assert!(err.contains("dreamd: dry run; nothing written"), "{err}");
        assert_eq!(fs::read(&jsonl).unwrap(), before);
        assert!(!root.wal_path().exists());
    }

    #[test]
    fn write_removes_the_id_and_closes_the_wal() {
        let (tmp, root, jsonl) = seed(&[learning('A', "alpha"), learning('B', "beta")]);

        let (r, out, _err) = run_capture(tmp.path(), None, &evt_id('A'), false, None);

        r.unwrap();
        assert_eq!(
            out,
            "removed=true lesson=untouched\ncleared: live_log recurrence_sidecar\n\
             verified: complete_in_store files=3 index_documents=none text=too_short\n\
             not_checked: git_history_contents git_unreachable_objects git_remotes_and_clones mcp_client_transcripts llm_providers daemon_home debug_stderr backups_and_sync freed_disk_blocks\n"
        );
        assert_eq!(ids(&jsonl), vec![evt_id('B')]);
        assert!(!root.wal_path().exists());
    }

    #[test]
    fn missing_id_is_ok_and_writes_no_proof() {
        let (tmp, _root, jsonl) = seed(&[learning('A', "alpha")]);
        let proof = tmp.path().join("receipt.json");

        let (r, out, _err) = run_capture(tmp.path(), None, &evt_id('Z'), false, Some(&proof));

        r.unwrap();
        assert_eq!(out, "removed=false lesson=untouched\n");
        assert!(!proof.exists());
        assert_eq!(ids(&jsonl), vec![evt_id('A')]);
    }

    #[test]
    fn proof_receipt_keeps_the_old_ledger_line_and_names_it_as_the_orphan() {
        let (tmp, root, _jsonl) = seed(&[learning('A', "alpha"), learning('B', "beta")]);
        let line = format!(
            "{{\"schema_version\":\"provenance/1.0\",\"kind\":\"index_doc\",\"from\":\"{0}\",\"to\":\"{0}\"}}\n",
            evt_id('A')
        );
        fs::create_dir_all(root.provenance_dir()).unwrap();
        fs::write(root.provenance_ledger(), &line).unwrap();
        let proof = tmp.path().join("receipt.json");

        let (r, out, _err) = run_capture(tmp.path(), None, &evt_id('A'), false, Some(&proof));

        r.unwrap();
        assert_eq!(
            out,
            format!(
                "removed=true lesson=untouched proof={}\ncleared: live_log recurrence_sidecar\n\
                 verified: complete_in_store files=5 index_documents=none text=too_short\n\
                 not_checked: git_history_contents git_unreachable_objects git_remotes_and_clones mcp_client_transcripts llm_providers daemon_home debug_stderr backups_and_sync freed_disk_blocks\n",
                proof.display()
            )
        );
        let ledger = fs::read_to_string(root.provenance_ledger()).unwrap();
        assert!(ledger.contains(line.trim_end()), "{ledger}");

        let text = fs::read_to_string(&proof).unwrap();
        // Signed with the key in this process's daemon home when that
        // folder exists (DMD-38); signing never creates it.
        if dreamd_core::signing::default_key_path()
            .and_then(|p| p.parent().map(|d| d.is_dir()))
            .unwrap_or(false)
        {
            assert!(
                matches!(
                    dreamd_core::signing::check_object(text.as_bytes()),
                    dreamd_core::signing::Check::Valid { .. }
                ),
                "{text}"
            );
        }
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["schema_version"], "forget-receipt/1.2");
        assert_eq!(
            v["cleared"],
            serde_json::json!(["live_log", "recurrence_sidecar"])
        );
        assert_eq!(v["remaining"], serde_json::json!([]));
        assert_eq!(v["event_id"], evt_id('A'));
        assert_eq!(
            v["root"],
            dreamd_core::provenance::verify(&root).unwrap().root
        );
        let orphans = v["orphans"].as_array().unwrap();
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0]["line"], 1);
        assert_eq!(orphans[0]["kind"], "index_doc");
        assert_eq!(orphans[0]["from"], evt_id('A'));
        assert_eq!(orphans[0]["to"], evt_id('A'));
    }

    #[cfg(unix)]
    #[test]
    fn live_daemon_socket_refuses_and_leaves_the_log() {
        let (tmp, _root, jsonl) = seed(&[learning('A', "alpha")]);
        let sock = tmp.path().join("dreamd.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let before = fs::read(&jsonl).unwrap();

        let (r, _out, _err) = run_capture(tmp.path(), Some(&sock), &evt_id('A'), false, None);

        assert!(matches!(r, Err(ForgetCliError::DaemonRunning)));
        assert_eq!(fs::read(&jsonl).unwrap(), before);
    }

    /// `forget` replaces the log by rename. While `dreamd watch` holds the
    /// project it must refuse, whatever socket path the probe looked at.
    #[cfg(unix)]
    #[test]
    fn refuses_while_watch_holds_the_project() {
        let (tmp, root, _jsonl) = seed(&[
            learning('A', "alpha"),
            learning('B', "beta"),
            learning('C', "gamma"),
        ]);
        dreamd_core::dream_cycle::run_in_process(tmp.path(), NOW_SEC, true, true, false)
            .expect("seed cycle");
        let before = crate::commands::store_bytes(&root);

        let _watch = WriterLock::acquire(&root, WriterKind::Watch).unwrap();
        let (r, _out, _err) = run_capture(tmp.path(), None, &evt_id('A'), false, None);

        let err = r.unwrap_err();
        assert!(matches!(err, ForgetCliError::WriterLock(_)), "got {err:?}");
        assert!(
            err.to_string()
                .contains(&format!("pid {} (watch)", std::process::id())),
            "{err}"
        );
        assert_eq!(crate::commands::store_bytes(&root), before);
    }

    #[test]
    fn absent_index_directory_stays_absent() {
        let (tmp, root, _jsonl) = seed(&[learning('A', "alpha"), learning('B', "beta")]);
        let index_dir = root.dreamd_dir().join("index");
        assert!(!index_dir.exists());

        let (r, _out, _err) = run_capture(tmp.path(), None, &evt_id('A'), false, None);

        r.unwrap();
        assert!(!index_dir.exists());
    }

    #[test]
    fn in_progress_status_maps_to_in_progress() {
        assert!(matches!(
            ForgetCliError::from(ForgetError::InProgress),
            ForgetCliError::InProgress
        ));
    }

    /// An `in_progress` with no WAL is stale: no cycle can run without the
    /// project writer lock, which `forget` holds. Taking the lock resets it,
    /// and the forget runs.
    #[test]
    fn stale_in_progress_is_reset_and_the_forget_runs() {
        let (tmp, root, jsonl) = seed(&[learning('A', "alpha"), learning('B', "beta")]);
        dreamd_core::daemon_state::update_daemon_state(&root, |s| {
            s.last_dream_cycle_status = "in_progress".to_string()
        })
        .unwrap();

        let (r, out, _err) = run_capture(tmp.path(), None, &evt_id('A'), false, None);

        r.unwrap();
        assert_eq!(
            out,
            "removed=true lesson=untouched\ncleared: live_log recurrence_sidecar\n\
             verified: complete_in_store files=3 index_documents=none text=too_short\n\
             not_checked: git_history_contents git_unreachable_objects git_remotes_and_clones mcp_client_transcripts llm_providers daemon_home debug_stderr backups_and_sync freed_disk_blocks\n"
        );
        assert_eq!(ids(&jsonl), vec![evt_id('B')]);
        assert_ne!(
            dreamd_core::wal::read_last_cycle_status(&root).unwrap(),
            "in_progress"
        );
    }

    #[cfg(unix)]
    #[test]
    fn forgotten_event_leaves_the_index() {
        use dreamd_core::server::{TantivyIndexHandle, DEFAULT_COMMIT_CADENCE};

        let (tmp, root, _jsonl) = seed(&[
            learning('A', "unique forget needle"),
            learning('B', "unrelated beta"),
        ]);
        let hits = |root: &AgentRoot| -> Vec<String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            // Released after the shutdown below, before `forget` takes it.
            let lock = WriterLock::acquire(root, WriterKind::Watch).unwrap();
            rt.block_on(async {
                let handle = TantivyIndexHandle::open(root, &lock, DEFAULT_COMMIT_CADENCE).unwrap();
                handle.reader().reload().unwrap();
                let (_schema, fields) = dreamd_core::index::build_schema();
                let ids: Vec<String> = dreamd_core::recall(
                    handle.reader(),
                    &fields,
                    "unique forget needle",
                    10,
                    NOW_SEC,
                )
                .unwrap()
                .into_iter()
                .map(|r| r.event_id)
                .collect();
                handle.shutdown().await.unwrap();
                ids
            })
        };

        assert!(hits(&root).contains(&evt_id('A')));

        let (r, out, _err) = run_capture(tmp.path(), None, &evt_id('A'), false, None);
        r.unwrap();
        assert_eq!(
            out,
            "removed=true lesson=untouched\ncleared: live_log recurrence_sidecar index\n\
             verified: complete_in_store files=18 index_documents=1 text=checked\n\
             not_checked: git_history_contents git_unreachable_objects git_remotes_and_clones mcp_client_transcripts llm_providers daemon_home debug_stderr backups_and_sync freed_disk_blocks\n"
        );

        assert!(!hits(&root).contains(&evt_id('A')));
    }
}

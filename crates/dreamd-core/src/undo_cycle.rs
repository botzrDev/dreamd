//! `dreamd undo-cycle <COMMIT>` (DMD-159): undo one dream cycle's output
//! from the state a store is normally in.
//!
//! **Why not `git revert`.** A cycle's autobiography commit holds the whole
//! episodic log as the cycle left it, so it also carries every append made
//! since the previous commit. The log only grows, so once anything is
//! appended after the cycle, `git revert` of that commit refuses (the log is
//! modified) or conflicts (the appends sit next to the lines it removes), and
//! a forget makes the conflict worse. Even when it applies, it deletes the
//! events that were appended before the cycle, which are not the cycle's
//! output.
//!
//! **What a cycle writes, and what the undo puts back.** Comparing the cycle
//! commit `C` with its parent `P`:
//!
//! - `LESSONS.md`: put back to `P`'s bytes (or removed, when `P` had none),
//!   but only when the live file still holds `C`'s bytes. When it holds
//!   anything else, a later cycle or a hand edit changed it, and the undo
//!   stops before changing anything and says what to do.
//! - Pins: a record whose `pinned` flag `C` changed gets `P`'s flag back, when
//!   the live record still has `C`'s flag. A record appended after `P` that
//!   `C` pinned as its lesson's citation is unpinned when that lesson goes
//!   back. A flag changed since (`dreamd archive --force-unpin`, a later
//!   cycle) is left as it is and reported.
//! - Decay: a record in `P` that `C` no longer holds was archived by the
//!   cycle. It goes back into the live log at its old place, unless the live
//!   log already holds the id or `provenance/removals.jsonl` says `dreamd
//!   forget` removed it. A forgotten event is never brought back.
//! - Every other line of the live log is kept byte for byte, so every event
//!   appended before or after the cycle stays.
//!
//! An event appended and archived inside one cycle's window was never in a
//! commit, so the undo cannot see it; it stays in the decay archive.
//!
//! The undo also refuses when the lessons it would put back cite an event
//! that was forgotten, because the lesson text can quote it.
//!
//! **On record.** The writes are one stage and one redo WAL
//! ([`CycleKind::Undo`]), so they land together or not at all. The same stage
//! appends one `undo-cycle/1.0` line to `provenance/undos.jsonl` (ids and
//! hashes, never content) and, when the lesson changes, `ended` and `started`
//! lines to the lesson history. The CLI then commits the two tracked files as
//! `dreamd: undo cycle <date>` with an `undoes: <oid>` trailer, through the
//! same gates as a cycle's commit ([`autobiography::commit_tracked`]).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat};
use dreamd_protocol::EventId;
use git2::{Oid, Repository};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::autobiography::{
    self, AutobiographyError, AutobiographyOutcome, StartCheck, COMMITTER_EMAIL, LESSONS_PATH,
    LOG_PATH,
};
use crate::episodic::{self, EpisodicError, RawLine};
use crate::layout::AgentRoot;
use crate::lessons;
use crate::provenance::{Ledger, REMOVALS_FILE_NAME};
use crate::report;
use crate::wal::{self, CycleKind, WalError};

/// `schema_version` of a line in [`UNDOS_FILE_NAME`].
pub const UNDO_SCHEMA_VERSION: &str = "undo-cycle/1.0";

/// The undo records, beside `ledger.jsonl` in `provenance/`.
pub const UNDOS_FILE_NAME: &str = "undos.jsonl";

/// Subject prefix of a dream cycle's autobiography commit.
pub const CYCLE_SUBJECT_PREFIX: &str = "dreamd: cycle ";

/// Subject prefix of an undo's commit.
pub const UNDO_SUBJECT_PREFIX: &str = "dreamd: undo cycle ";

/// `provenance/undos.jsonl` for `root`.
#[must_use]
pub fn undos_path(root: &AgentRoot) -> PathBuf {
    root.provenance_dir().join(UNDOS_FILE_NAME)
}

/// Why an undo did not run. Every refusal is returned before anything is
/// written.
#[derive(Debug, thiserror::Error)]
pub enum UndoError {
    /// No git repository at or above the project root.
    #[error(
        "no git repository holds this project, so there is no dream cycle commit to undo. \
         Nothing was changed"
    )]
    NoRepo,
    /// The argument names no commit.
    #[error("{0:?} names no commit in this repository. Nothing was changed")]
    BadRevision(String),
    /// The commit is not a dream cycle's commit.
    #[error(
        "{commit} is not a dream cycle commit (its subject is {subject:?}). Pass a commit whose \
         subject starts with `dreamd: cycle`; `git log --oneline --grep '^dreamd: cycle'` lists \
         them. Nothing was changed"
    )]
    NotACycle { commit: String, subject: String },
    /// The commit has more than one parent.
    #[error("{0} is a merge commit, and a dream cycle commit has one parent. Nothing was changed")]
    Merge(String),
    /// `LESSONS.md` holds bytes that are neither the cycle's nor its parent's.
    #[error("{}", lessons_changed_message(.commit, .path, .later_cycles))]
    LessonsChanged {
        commit: String,
        path: String,
        later_cycles: Vec<String>,
    },
    /// The lessons the undo would put back cite events `dreamd forget` removed.
    #[error(
        "the lessons before {commit} were built from {}, which `dreamd forget` removed. Putting \
         them back could bring the forgotten text back, so the undo stops here. Nothing was \
         changed",
        .ids.join(", ")
    )]
    RestoresForgotten { commit: String, ids: Vec<String> },
    /// `state.json` says a dream cycle is in progress.
    #[error("a dream cycle is in progress; let it finish, then run this again")]
    InProgress,
    #[error("git: {0}")]
    Git(#[from] git2::Error),
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("episodic: {0}")]
    Episodic(#[from] EpisodicError),
    #[error("{0}")]
    Wal(#[from] WalError),
    #[error("{0}")]
    Autobiography(#[from] AutobiographyError),
}

fn lessons_changed_message(commit: &str, path: &str, later_cycles: &[String]) -> String {
    if later_cycles.is_empty() {
        format!(
            "{path} changed after {commit}, and not by a dream cycle. Commit or discard that \
             edit with git, then run this again. Nothing was changed"
        )
    } else {
        format!(
            "{path} changed after {commit}: later dream cycles rewrote it ({}). Undo those \
             first, newest first, with `dreamd undo-cycle <commit>`, then run this again. \
             Nothing was changed",
            later_cycles.join(", ")
        )
    }
}

/// What the undo does to `LESSONS.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LessonsAction {
    /// The cycle did not change `LESSONS.md`.
    Unchanged,
    /// Put back to the bytes the parent commit held.
    Restored,
    /// Removed: the parent commit had no `LESSONS.md`.
    Removed,
    /// The live file already holds the parent's bytes.
    AlreadyUndone,
}

impl LessonsAction {
    /// Stable token for CLI output and the record.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Restored => "restored",
            Self::Removed => "removed",
            Self::AlreadyUndone => "already_undone",
        }
    }
}

/// What [`plan`] found. [`apply`] writes it.
#[derive(Debug, Clone)]
pub struct UndoPlan {
    /// The cycle commit, full hex.
    pub cycle: String,
    /// The cycle's date, from its subject (`dreamd: cycle <date>`).
    pub cycle_date: String,
    pub lessons: LessonsAction,
    /// Records whose `pinned` flag goes back to the parent's value.
    pub pins_reverted: Vec<EventId>,
    /// Records the cycle archived that go back into the live log.
    pub restored: Vec<EventId>,
    /// Records the cycle archived that `dreamd forget` removed since. They
    /// stay out.
    pub kept_forgotten: Vec<EventId>,
    /// Records whose `pinned` flag changed after the cycle. Left as they are.
    pub changed_since: Vec<EventId>,
    next_log: Option<Vec<u8>>,
    /// `Some(Some)` writes `LESSONS.md`, `Some(None)` removes it.
    next_lessons: Option<Option<Vec<u8>>>,
    prior_cluster: Option<String>,
    next_cluster: Option<String>,
}

impl UndoPlan {
    /// True when the undo would write nothing.
    #[must_use]
    pub fn is_noop(&self) -> bool {
        self.next_log.is_none() && self.next_lessons.is_none()
    }

    /// The undo's commit message: `dreamd: undo cycle <date>` and the
    /// `undoes:` trailer.
    #[must_use]
    pub fn commit_message(&self) -> String {
        format!(
            "{UNDO_SUBJECT_PREFIX}{}\n\nundoes: {}",
            self.cycle_date, self.cycle
        )
    }
}

/// One line of `provenance/undos.jsonl`. Ids and hashes, never content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoRecord {
    pub schema_version: String,
    /// When the undo ran, RFC 3339 UTC to the second.
    pub at: String,
    /// The cycle commit undone.
    pub cycle: String,
    pub lessons: LessonsAction,
    /// SHA-256 of `LESSONS.md` after the undo; `None` when absent.
    pub lessons_sha256: Option<String>,
    pub pins_reverted: Vec<String>,
    pub restored: Vec<String>,
    pub kept_forgotten: Vec<String>,
    pub changed_since: Vec<String>,
}

/// Plan the undo of the cycle commit `rev` names, reading the live store.
/// Writes nothing. The caller holds the project writer lock, so the live
/// files cannot change between this read and [`apply`].
pub fn plan(agent_root: &AgentRoot, rev: &str) -> Result<UndoPlan, UndoError> {
    let Some(view) = autobiography::open_repo(agent_root.project_root())? else {
        return Err(UndoError::NoRepo);
    };
    let repo = &view.repo;
    let commit = repo
        .revparse_single(rev)
        .and_then(|o| o.peel_to_commit())
        .map_err(|_| UndoError::BadRevision(rev.to_string()))?;
    let short = short_id(repo, commit.id());
    let subject = commit.summary().ok().flatten().unwrap_or("").to_string();
    let committer_email = commit.committer().email().unwrap_or("").to_string();
    let Some(cycle_date) = subject.strip_prefix(CYCLE_SUBJECT_PREFIX) else {
        return Err(UndoError::NotACycle {
            commit: short,
            subject,
        });
    };
    if committer_email != COMMITTER_EMAIL {
        return Err(UndoError::NotACycle {
            commit: short,
            subject,
        });
    }
    if commit.parent_count() > 1 {
        return Err(UndoError::Merge(short));
    }
    let parent = commit.parents().next();

    let lessons_rel = view.prefix.join(LESSONS_PATH);
    let log_rel = view.prefix.join(LOG_PATH);
    let blob = |c: Option<&git2::Commit<'_>>, rel: &Path| -> Result<Option<Vec<u8>>, UndoError> {
        let Some(c) = c else { return Ok(None) };
        match c.tree()?.get_path(rel) {
            Ok(entry) => Ok(Some(repo.find_blob(entry.id())?.content().to_vec())),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    };
    let c_lessons = blob(Some(&commit), &lessons_rel)?;
    let p_lessons = blob(parent.as_ref(), &lessons_rel)?;
    let c_log = blob(Some(&commit), &log_rel)?.unwrap_or_default();
    let p_log = blob(parent.as_ref(), &log_rel)?.unwrap_or_default();

    let live_lessons = read_if_present(&agent_root.lessons_md())?;
    let forgotten = forgotten_ids(agent_root)?;

    // LESSONS.md.
    let (lessons_action, next_lessons) = if c_lessons == p_lessons {
        (LessonsAction::Unchanged, None)
    } else if live_lessons == p_lessons {
        (LessonsAction::AlreadyUndone, None)
    } else if live_lessons == c_lessons {
        if let Some(bytes) = &p_lessons {
            let cited = lesson_ids(bytes);
            let hit: Vec<String> = cited
                .into_iter()
                .filter(|id| forgotten.contains(id))
                .collect();
            if !hit.is_empty() {
                return Err(UndoError::RestoresForgotten {
                    commit: short,
                    ids: hit,
                });
            }
            (LessonsAction::Restored, Some(Some(bytes.clone())))
        } else {
            (LessonsAction::Removed, Some(None))
        }
    } else {
        let later_cycles = later_lesson_cycles(repo, commit.id(), &lessons_rel)?;
        return Err(UndoError::LessonsChanged {
            commit: short,
            path: lessons_rel.to_string_lossy().into_owned(),
            later_cycles,
        });
    };

    // The log.
    let p_raw = episodic::raw_lines(&p_log);
    let c_raw = episodic::raw_lines(&c_log);
    let live_raw = episodic::read_raw(&agent_root.episodic_jsonl())?;
    let c_pins: HashMap<&str, bool> = c_raw
        .iter()
        .filter_map(|l| l.parsed.as_ref())
        .map(|r| (r.id.as_str(), r.pinned))
        .collect();
    let live_pins: HashMap<&str, bool> = live_raw
        .iter()
        .filter_map(|l| l.parsed.as_ref())
        .map(|r| (r.id.as_str(), r.pinned))
        .collect();

    let mut pins: HashMap<EventId, bool> = HashMap::new();
    let mut pins_reverted = Vec::new();
    let mut changed_since = Vec::new();
    let mut restored_at: Vec<usize> = Vec::new();
    let mut kept_forgotten = Vec::new();
    let mut seen = HashSet::new();
    for (i, line) in p_raw.iter().enumerate() {
        let Some(rec) = &line.parsed else { continue };
        if !seen.insert(rec.id.as_str()) {
            continue;
        }
        match c_pins.get(rec.id.as_str()) {
            Some(&c_pinned) if c_pinned != rec.pinned => match live_pins.get(rec.id.as_str()) {
                Some(&live) if live == c_pinned => {
                    pins.insert(rec.id.clone(), rec.pinned);
                    pins_reverted.push(rec.id.clone());
                }
                Some(_) => changed_since.push(rec.id.clone()),
                None => {}
            },
            Some(_) => {}
            None => {
                if live_pins.contains_key(rec.id.as_str()) {
                    continue;
                }
                if forgotten.contains(rec.id.as_str()) {
                    kept_forgotten.push(rec.id.clone());
                } else {
                    restored_at.push(i);
                }
            }
        }
    }

    // A record appended after the parent commit that the cycle pinned as its
    // lesson's citation was not pinned before the cycle. When the lesson goes
    // back, so does that pin, unless the restored lessons cite it too.
    if next_lessons.is_some() {
        let p_ids: HashSet<&str> = p_raw
            .iter()
            .filter_map(|l| l.parsed.as_ref().map(|r| r.id.as_str()))
            .collect();
        let c_cited: BTreeSet<String> = c_lessons
            .as_deref()
            .map(lesson_ids)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let p_cited: BTreeSet<String> = p_lessons
            .as_deref()
            .map(lesson_ids)
            .unwrap_or_default()
            .into_iter()
            .collect();
        for rec in c_raw.iter().filter_map(|l| l.parsed.as_ref()) {
            let id = rec.id.as_str();
            if p_ids.contains(id) || !rec.pinned || !c_cited.contains(id) || p_cited.contains(id) {
                continue;
            }
            match live_pins.get(id) {
                Some(true) if !pins.contains_key(&rec.id) => {
                    pins.insert(rec.id.clone(), false);
                    pins_reverted.push(rec.id.clone());
                }
                Some(false) => changed_since.push(rec.id.clone()),
                _ => {}
            }
        }
    }

    let next_log = if pins.is_empty() && restored_at.is_empty() {
        None
    } else {
        let patched = episodic::patch_lines(&live_raw, &pins, &HashSet::new())?;
        let base = episodic::raw_lines(&patched);
        Some(insert_restored(&base, &p_raw, &restored_at))
    };
    let restored = restored_at
        .iter()
        .filter_map(|&i| p_raw[i].parsed.as_ref().map(|r| r.id.clone()))
        .collect();

    let (prior_cluster, next_cluster) = match &next_lessons {
        Some(next) => (
            live_lessons.as_deref().and_then(lesson_cluster),
            next.as_deref().and_then(lesson_cluster),
        ),
        None => (None, None),
    };

    Ok(UndoPlan {
        cycle: commit.id().to_string(),
        cycle_date: cycle_date.trim().to_string(),
        lessons: lessons_action,
        pins_reverted,
        restored,
        kept_forgotten,
        changed_since,
        next_log,
        next_lessons,
        prior_cluster,
        next_cluster,
    })
}

/// Write `plan` in one stage: the log, `LESSONS.md`, the lesson history and
/// the undo record. The caller holds the project writer lock (`ledger` is its
/// appender) and has checked that no daemon is live. A plan that writes
/// nothing opens no stage.
pub fn apply(
    agent_root: &AgentRoot,
    ledger: &Ledger,
    plan: &UndoPlan,
    now_sec: i64,
) -> Result<(), UndoError> {
    if plan.is_noop() {
        return Ok(());
    }
    if wal::read_last_cycle_status(agent_root)? == "in_progress" {
        return Err(UndoError::InProgress);
    }
    let at = DateTime::from_timestamp(now_sec, 0).unwrap_or(DateTime::UNIX_EPOCH);
    wal::stage_and_commit(
        agent_root,
        CycleKind::Undo,
        now_sec,
        ledger,
        |stage| -> Result<(), UndoError> {
            if let Some(log) = &plan.next_log {
                stage.put(&agent_root.episodic_jsonl(), log)?;
            }
            let lessons_after = match &plan.next_lessons {
                Some(Some(bytes)) => {
                    stage.put(&agent_root.lessons_md(), bytes)?;
                    Some(bytes.clone())
                }
                Some(None) => {
                    stage.unlink(&agent_root.lessons_md())?;
                    None
                }
                None => read_if_present(&agent_root.lessons_md())?,
            };

            let history = report::history_lines(
                plan.prior_cluster.as_deref(),
                plan.next_cluster.as_deref(),
                &BTreeSet::new(),
                &BTreeSet::new(),
                at,
            );
            if !history.is_empty() {
                let path = report::history_path(agent_root);
                let mut bytes = stage.read(&path)?.unwrap_or_default();
                push_lines(&mut bytes, &history)?;
                stage.put(&path, &bytes)?;
            }

            let record = UndoRecord {
                schema_version: UNDO_SCHEMA_VERSION.to_string(),
                at: at.to_rfc3339_opts(SecondsFormat::Secs, true),
                cycle: plan.cycle.clone(),
                lessons: plan.lessons,
                lessons_sha256: lessons_after.as_deref().map(sha256_hex),
                pins_reverted: ids(&plan.pins_reverted),
                restored: ids(&plan.restored),
                kept_forgotten: ids(&plan.kept_forgotten),
                changed_since: ids(&plan.changed_since),
            };
            let path = undos_path(agent_root);
            let mut bytes = stage.read(&path)?.unwrap_or_default();
            push_lines(&mut bytes, std::slice::from_ref(&record))?;
            stage.put(&path, &bytes)?;
            Ok(())
        },
    )
}

/// Commit the undo's two tracked files through the cycle commit's gates.
/// `start` is the check taken before [`apply`] wrote anything.
pub fn commit(
    agent_root: &AgentRoot,
    plan: &UndoPlan,
    start: &StartCheck,
) -> Result<AutobiographyOutcome, UndoError> {
    Ok(autobiography::commit_tracked(agent_root, start, || {
        plan.commit_message()
    })?)
}

/// The lines of `undos.jsonl` that parse. Absent is empty.
pub fn read_records(agent_root: &AgentRoot) -> io::Result<Vec<UndoRecord>> {
    let bytes = match std::fs::read(undos_path(agent_root)) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(bytes
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect())
}

/// `base` with the parent's lines at `restored_at` put back. Each goes
/// before the first later parent record the log still holds, or else after
/// the last earlier one, or else first.
fn insert_restored(base: &[RawLine], p_raw: &[RawLine], restored_at: &[usize]) -> Vec<u8> {
    let pos: HashMap<&str, usize> = base
        .iter()
        .enumerate()
        .filter_map(|(i, l)| l.parsed.as_ref().map(|r| (r.id.as_str(), i)))
        .collect();
    let p_ids: Vec<Option<&str>> = p_raw
        .iter()
        .map(|l| l.parsed.as_ref().map(|r| r.id.as_str()))
        .collect();
    // (slot, parent index): slot k means "before base line k".
    let mut inserts: Vec<(usize, usize)> = Vec::new();
    for &i in restored_at {
        let after = p_ids[i + 1..]
            .iter()
            .flatten()
            .find_map(|id| pos.get(id).copied());
        let slot = match after {
            Some(k) => k,
            None => p_ids[..i]
                .iter()
                .rev()
                .flatten()
                .find_map(|id| pos.get(id).map(|k| k + 1))
                .unwrap_or(0),
        };
        inserts.push((slot, i));
    }
    inserts.sort_unstable();
    let mut out = Vec::new();
    let mut next = inserts.iter().peekable();
    for (k, line) in base.iter().enumerate() {
        while let Some(&&(slot, i)) = next.peek() {
            if slot != k {
                break;
            }
            push_raw(&mut out, &p_raw[i].bytes);
            next.next();
        }
        out.extend_from_slice(&line.bytes);
    }
    for &(_, i) in next {
        push_raw(&mut out, &p_raw[i].bytes);
    }
    out
}

/// Append one log line, adding its `\n` (a parent's last line may lack one),
/// and keep `out` line-aligned first.
fn push_raw(out: &mut Vec<u8>, line: &[u8]) {
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    out.extend_from_slice(line);
    if !line.ends_with(b"\n") {
        out.push(b'\n');
    }
}

fn push_lines<T: Serialize>(bytes: &mut Vec<u8>, lines: &[T]) -> io::Result<()> {
    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    for line in lines {
        bytes.extend_from_slice(&serde_json::to_vec(line).map_err(io::Error::other)?);
        bytes.push(b'\n');
    }
    Ok(())
}

/// Event ids `provenance/removals.jsonl` records as forgotten.
fn forgotten_ids(agent_root: &AgentRoot) -> io::Result<HashSet<String>> {
    let path = agent_root.provenance_dir().join(REMOVALS_FILE_NAME);
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(e) => return Err(e),
    };
    Ok(bytes
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
        .filter_map(|v| v.get("event_id")?.as_str().map(str::to_string))
        .collect())
}

/// The event ids a `LESSONS.md` names: its citations and every lesson id.
/// Unparsable text falls back to every `evt_` token in it.
fn lesson_ids(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut out: BTreeSet<String> = match lessons::parse_lessons_file(&text) {
        Ok(file) => file
            .citations
            .into_iter()
            .chain(file.lessons.into_iter().map(|l| l.id))
            .collect(),
        Err(_) => BTreeSet::new(),
    };
    for (i, _) in text.match_indices("evt_") {
        let token: String = text[i..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if token.len() == 30 {
            out.insert(token);
        }
    }
    out.into_iter().collect()
}

fn lesson_cluster(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    lessons::parse_lessons_file(text)
        .ok()
        .map(|f| f.cluster_key)
}

/// Dream cycle commits after `cycle` on HEAD's first-parent line that changed
/// `LESSONS.md`, newest first, as short ids.
fn later_lesson_cycles(
    repo: &Repository,
    cycle: Oid,
    lessons_rel: &Path,
) -> Result<Vec<String>, UndoError> {
    let mut out = Vec::new();
    let Some(head) = autobiography::head_commit(repo)? else {
        return Ok(out);
    };
    let mut walk = repo.revwalk()?;
    walk.simplify_first_parent()?;
    walk.push(head.id())?;
    for oid in walk {
        let oid = oid?;
        if oid == cycle {
            break;
        }
        let c = repo.find_commit(oid)?;
        let subject = c.summary().ok().flatten().unwrap_or("");
        if !subject.starts_with(CYCLE_SUBJECT_PREFIX) {
            continue;
        }
        let entry = |c: &git2::Commit<'_>| {
            c.tree()
                .ok()
                .and_then(|t| t.get_path(lessons_rel).ok().map(|e| e.id()))
        };
        let parent = c.parents().next();
        if entry(&c) != parent.as_ref().and_then(entry) {
            out.push(short_id(repo, oid));
        }
    }
    Ok(out)
}

fn short_id(repo: &Repository, oid: Oid) -> String {
    repo.find_object(oid, None)
        .ok()
        .and_then(|o| o.short_id().ok())
        .and_then(|b| b.as_str().ok().map(str::to_string))
        .unwrap_or_else(|| oid.to_string()[..7].to_string())
}

fn read_if_present(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn ids(v: &[EventId]) -> Vec<String> {
    v.iter().map(|id| id.as_str().to_string()).collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::episodic::raw_lines;

    fn line(id: &str) -> String {
        format!(
            "{{\"schema_version\":\"1.0.0\",\"id\":\"{id}\",\"timestamp\":\"2026-01-01T00:00:00Z\",\
             \"pain\":5.0,\"importance\":5.0,\"skill_action\":\"t::t\",\
             \"source_harness\":\"claude-code\",\"content\":\"c\"}}\n"
        )
    }

    fn evt(n: char) -> String {
        format!("evt_01ARZ3NDEKTSV4RRFFQ69G5FA{n}")
    }

    fn log(ns: &str) -> Vec<u8> {
        ns.chars()
            .map(|n| line(&evt(n)))
            .collect::<String>()
            .into_bytes()
    }

    fn order(bytes: &[u8]) -> String {
        raw_lines(bytes)
            .iter()
            .filter_map(|l| l.parsed.as_ref())
            .map(|r| r.id.as_str().chars().last().unwrap())
            .collect()
    }

    /// Restore the parent lines whose ids end in `restore` into `live`.
    fn restore(parent: &str, live: &str, restore: &str) -> String {
        let p = raw_lines(&log(parent));
        let base = raw_lines(&log(live));
        let at: Vec<usize> = parent
            .chars()
            .enumerate()
            .filter(|(_, n)| restore.contains(*n))
            .map(|(i, _)| i)
            .collect();
        order(&insert_restored(&base, &p, &at))
    }

    #[test]
    fn restored_line_goes_back_before_the_next_parent_record() {
        assert_eq!(restore("1234", "134", "2"), "1234");
    }

    #[test]
    fn later_appends_stay_after_a_restored_tail() {
        assert_eq!(restore("1234", "1235", "4"), "12345");
    }

    #[test]
    fn restored_head_goes_first() {
        assert_eq!(restore("123", "23", "1"), "123");
    }

    #[test]
    fn neighbours_forgotten_too_falls_back_to_an_earlier_record() {
        // 3 was forgotten and 4 archived; 4 goes after 2, before the append 5.
        assert_eq!(restore("1234", "125", "4"), "1245");
    }

    #[test]
    fn several_restores_keep_parent_order() {
        assert_eq!(restore("123456", "146", "235"), "123456");
    }

    #[test]
    fn nothing_left_puts_restored_lines_first() {
        assert_eq!(restore("12", "9", "12"), "129");
    }

    #[test]
    fn a_parent_line_without_newline_is_ended() {
        let mut parent = log("12");
        parent.pop();
        let p = raw_lines(&parent);
        let base = raw_lines(&log("1"));
        let out = insert_restored(&base, &p, &[1]);
        assert!(out.ends_with(b"\n"));
        assert_eq!(order(&out), "12");
    }

    #[test]
    fn lesson_ids_finds_cited_tokens() {
        let text = format!("cites {} and {}, not evt_short", evt('1'), evt('2'));
        assert_eq!(lesson_ids(text.as_bytes()), vec![evt('1'), evt('2')]);
    }
}

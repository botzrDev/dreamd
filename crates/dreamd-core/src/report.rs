//! `dreamd report`: repeat failures per cluster, before and after a lesson
//! (DMD-127).
//!
//! The report answers one question: after a dream cycle turned a repeated
//! problem into a lesson, did the agents log that problem less often? For each
//! cluster that got a lesson it counts the events in a fixed window before the
//! lesson started and in the same-length window after, and compares that
//! change with promoted clusters that never got a lesson. The metric is
//! defined in `docs/report.md`.
//!
//! Two parts live here:
//!
//! - **Lesson history.** [`stage_history`] runs inside a dream cycle's or a
//!   forget's stage, before [`Stage::apply_plan`], and appends to
//!   `.agent/.dreamd/report/lessons.jsonl` when the lesson cluster changes or,
//!   for a dream cycle, when a cluster is newly promoted. It goes through the
//!   same redo WAL as `LESSONS.md`, so a crash cannot split them. Lines hold
//!   cluster keys and times only: no event id, no content.
//! - **The report.** [`build`] reads the live log, the decay archive, the
//!   lesson history and, for the time before that file's first line, the
//!   `dreamd: cycle` commits in git. It takes no lock and writes nothing.
//!   [`to_share`] replaces every cluster key with an HMAC-SHA256 under a
//!   per-project salt for the file a partner sends back.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use dreamd_protocol::AgentLearning;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::autobiography;
use crate::consolidation;
use crate::episodic;
use crate::holdout::{self, Arm, Assignment, Pilot};
use crate::index::RecurrenceSidecar;
use crate::layout::AgentRoot;
use crate::lessons;
use crate::plan::{CyclePlan, LessonsChange};
use crate::stage::Stage;
use crate::wal::CycleKind;

/// `schema_version` of every line in `lessons.jsonl`.
pub const HISTORY_SCHEMA_VERSION: &str = "lesson-history/1.0";
/// `schema_version` of the `--json` and `--share` report.
pub const REPORT_SCHEMA_VERSION: &str = "dreamd-report/1.0";
/// `schema_version` of a report with a holdout section (DMD-146): 1.0 and
/// `holdout`.
pub const REPORT_SCHEMA_VERSION_HOLDOUT: &str = "dreamd-report/1.1";
/// The default window, in days.
pub const DEFAULT_WINDOW_DAYS: u32 = 28;
/// A cluster whose after window is shorter than this many days (or than the
/// window, when the window is shorter) is listed but left out of the headline.
pub const MIN_AFTER_DAYS: u32 = 14;
/// The subject prefix of a dream cycle's autobiography commit.
const CYCLE_COMMIT_PREFIX: &str = "dreamd: cycle";
const DAY_SEC: i64 = 86_400;

/// `.agent/.dreamd/report/`: the only directory the report feature writes.
#[must_use]
pub fn report_dir(root: &AgentRoot) -> PathBuf {
    root.dreamd_dir().join("report")
}

/// `.agent/.dreamd/report/lessons.jsonl`: the lesson history.
#[must_use]
pub fn history_path(root: &AgentRoot) -> PathBuf {
    report_dir(root).join("lessons.jsonl")
}

/// `.agent/.dreamd/report/salt`: the `--share` key. Never printed.
#[must_use]
pub fn salt_path(root: &AgentRoot) -> PathBuf {
    report_dir(root).join("salt")
}

// ---------------------------------------------------------------------------
// Lesson history
// ---------------------------------------------------------------------------

/// What a history line records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// The cluster got the lesson.
    Started,
    /// The cluster's lesson was replaced or removed.
    Ended,
    /// A dream cycle promoted the cluster and the previous sidecar did not
    /// list it.
    Promoted,
}

/// One line of `lessons.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryLine {
    pub schema_version: String,
    pub at: DateTime<Utc>,
    pub cluster_key: String,
    pub change: Change,
}

impl HistoryLine {
    fn new(at: DateTime<Utc>, cluster_key: &str, change: Change) -> Self {
        Self {
            schema_version: HISTORY_SCHEMA_VERSION.to_string(),
            at,
            cluster_key: cluster_key.to_string(),
            change,
        }
    }
}

/// The lines one commit appends: `ended` for each prior lesson cluster the
/// next set lacks and `started` for each next one the prior set lacks, each
/// in key order, then `promoted` for each key in `next_promoted` and not in
/// `prior_promoted`, in key order. A `LESSONS.md` can hold a lesson for
/// several clusters (DMD-145), so a lesson is a set of keys. Pure.
#[must_use]
pub fn history_lines(
    prior_lessons: &BTreeSet<String>,
    next_lessons: &BTreeSet<String>,
    prior_promoted: &BTreeSet<String>,
    next_promoted: &BTreeSet<String>,
    at: DateTime<Utc>,
) -> Vec<HistoryLine> {
    let mut out = Vec::new();
    for key in prior_lessons.difference(next_lessons) {
        out.push(HistoryLine::new(at, key, Change::Ended));
    }
    for key in next_lessons.difference(prior_lessons) {
        out.push(HistoryLine::new(at, key, Change::Started));
    }
    for key in next_promoted.difference(prior_promoted) {
        out.push(HistoryLine::new(at, key, Change::Promoted));
    }
    out
}

/// The cluster keys of a `LESSONS.md`, one per section (DMD-145); empty when
/// absent or unparsable.
pub(crate) fn lesson_clusters(bytes: Option<&[u8]>) -> BTreeSet<String> {
    bytes
        .and_then(|b| std::str::from_utf8(b).ok())
        .and_then(|text| lessons::parse_lessons_doc(text).ok())
        .map(|doc| doc.cluster_keys().map(str::to_string).collect())
        .unwrap_or_default()
}

/// The cluster keys a `recurrence_counts.json` lists; empty when absent or
/// unparsable.
fn sidecar_keys(bytes: Option<&[u8]>) -> BTreeSet<String> {
    bytes
        .and_then(|b| serde_json::from_slice::<RecurrenceSidecar>(b).ok())
        .map(|s| s.clusters.into_iter().map(|c| c.skill_action).collect())
        .unwrap_or_default()
}

/// Stage the history lines `plan` produces, appended to the current
/// `lessons.jsonl`. Call before [`Stage::apply_plan`]: the prior lesson and
/// sidecar are read through the stage, so they must still be the live files.
///
/// The prior lesson clusters are the live `LESSONS.md`'s; the next are the
/// plan's ([`LessonsChange::Keep`] keeps the prior). Promotions are recorded
/// for a dream cycle only; a forget records only the `ended` of a lesson it
/// unlinks. Stages nothing when there is no line to append.
pub fn stage_history(
    stage: &mut Stage,
    plan: &CyclePlan,
    now_sec: i64,
    kind: CycleKind,
) -> io::Result<()> {
    let root = stage.agent_root().clone();
    let prior_lessons = lesson_clusters(stage.read(&root.lessons_md())?.as_deref());
    let next_lessons = match &plan.lessons {
        LessonsChange::Keep => prior_lessons.clone(),
        LessonsChange::Write(doc) => doc.cluster_keys().map(str::to_string).collect(),
        LessonsChange::Unlink => BTreeSet::new(),
    };
    let (prior_promoted, next_promoted) = match (kind, &plan.sidecar) {
        (CycleKind::Dream, Some(next)) => {
            let sidecar = root.semantic_dir().join("recurrence_counts.json");
            (
                sidecar_keys(stage.read(&sidecar)?.as_deref()),
                sidecar_keys(Some(next)),
            )
        }
        _ => (BTreeSet::new(), BTreeSet::new()),
    };
    let at = DateTime::from_timestamp(now_sec, 0).unwrap_or(DateTime::UNIX_EPOCH);
    let lines = history_lines(
        &prior_lessons,
        &next_lessons,
        &prior_promoted,
        &next_promoted,
        at,
    );
    if lines.is_empty() {
        return Ok(());
    }
    let path = history_path(&root);
    let mut bytes = stage.read(&path)?.unwrap_or_default();
    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    for line in &lines {
        let json = serde_json::to_string(line).map_err(io::Error::other)?;
        bytes.extend_from_slice(json.as_bytes());
        bytes.push(b'\n');
    }
    stage.put(&path, &bytes)
}

/// Read `lessons.jsonl`. Absent is empty; a line that does not parse is
/// skipped.
pub fn read_history(root: &AgentRoot) -> io::Result<Vec<HistoryLine>> {
    let bytes = match fs::read(history_path(root)) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(bytes
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<HistoryLine>(line).ok())
        .collect())
}

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

/// Where a cluster's start came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistorySource {
    /// `.agent/.dreamd/report/lessons.jsonl`.
    LessonsFile,
    /// The `dreamd: cycle` commits in the project's git history.
    Git,
}

/// One history fact, from either source.
#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    pub at: DateTime<Utc>,
    pub cluster_key: String,
    pub change: Change,
    pub source: HistorySource,
}

/// Every event the store still holds: the live log, then the decay archive
/// (`.dreamd/snapshots/*.jsonl`), one record per id. Lines that do not parse
/// are skipped. An absent file is empty; any other read error is returned.
pub fn load_events(root: &AgentRoot) -> io::Result<Vec<AgentLearning>> {
    let mut paths = vec![root.episodic_jsonl()];
    match fs::read_dir(root.snapshots_dir()) {
        Ok(entries) => {
            let mut archived: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                .collect();
            archived.sort();
            paths.extend(archived);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut seen = HashSet::new();
    let mut events = Vec::new();
    for path in paths {
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for line in episodic::raw_lines(&bytes) {
            if let Some(event) = line.parsed {
                if seen.insert(event.id.clone()) {
                    events.push(event);
                }
            }
        }
    }
    Ok(events)
}

/// History rebuilt from git: at each `dreamd: cycle` commit reachable from
/// HEAD, oldest first, the cluster of the committed `LESSONS.md` gives
/// `started` and `ended` marks, and the clusters the cycle would have
/// promoted from `events` at the commit time give a `promoted` mark the first
/// time each appears. The promotion replay uses the events the store holds
/// now, so it approximates the sidecar each cycle wrote.
///
/// `Ok(empty)` when the project is in no git repository or HEAD is unborn.
pub fn git_marks(root: &AgentRoot, events: &[AgentLearning]) -> Result<Vec<Mark>, String> {
    let view = match autobiography::open_repo(root.project_root()) {
        Ok(Some(view)) => view,
        Ok(None) => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    let repo = &view.repo;
    let git = |e: git2::Error| e.to_string();
    let lessons_rel = view
        .prefix
        .join(".agent/semantic/LESSONS.md")
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");

    let head = match repo.head() {
        Ok(head) => head.peel_to_commit().map_err(git)?,
        Err(e)
            if matches!(
                e.code(),
                git2::ErrorCode::UnbornBranch | git2::ErrorCode::NotFound
            ) =>
        {
            return Ok(Vec::new())
        }
        Err(e) => return Err(e.to_string()),
    };
    let mut walk = repo.revwalk().map_err(git)?;
    walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::TIME | git2::Sort::REVERSE)
        .map_err(git)?;
    walk.push(head.id()).map_err(git)?;

    let mut marks = Vec::new();
    let mut lessons_now: BTreeSet<String> = BTreeSet::new();
    let mut promoted: BTreeSet<String> = BTreeSet::new();
    for oid in walk {
        let commit = repo.find_commit(oid.map_err(git)?).map_err(git)?;
        if !commit
            .message()
            .is_ok_and(|m| m.starts_with(CYCLE_COMMIT_PREFIX))
        {
            continue;
        }
        let Some(at) = DateTime::from_timestamp(commit.time().seconds(), 0) else {
            continue;
        };
        let tree = commit.tree().map_err(git)?;
        let bytes = match tree.get_path(Path::new(&lessons_rel)) {
            Ok(entry) => repo
                .find_blob(entry.id())
                .ok()
                .map(|b| b.content().to_vec()),
            Err(e) if e.code() == git2::ErrorCode::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        let next = lesson_clusters(bytes.as_deref());
        for key in lessons_now.difference(&next) {
            marks.push(git_mark(at, key, Change::Ended));
        }
        for key in next.difference(&lessons_now) {
            marks.push(git_mark(at, key, Change::Started));
        }
        lessons_now = next;
        let upto: Vec<AgentLearning> = events
            .iter()
            .filter(|e| e.timestamp <= at)
            .cloned()
            .collect();
        for cluster in consolidation::compute_promoted_clusters(&upto, at.timestamp()) {
            if promoted.insert(cluster.cluster_key.clone()) {
                marks.push(git_mark(at, &cluster.cluster_key, Change::Promoted));
            }
        }
    }
    Ok(marks)
}

fn git_mark(at: DateTime<Utc>, key: &str, change: Change) -> Mark {
    Mark {
        at,
        cluster_key: key.to_string(),
        change,
        source: HistorySource::Git,
    }
}

/// Merge the two sources: git marks from before the history file's first
/// line, then the file's lines. With no file, git alone.
#[must_use]
pub fn merge_marks(file: &[HistoryLine], git: &[Mark]) -> Vec<Mark> {
    let cutoff = file.iter().map(|l| l.at).min();
    let mut out: Vec<Mark> = git
        .iter()
        .filter(|m| cutoff.is_none_or(|c| m.at < c))
        .cloned()
        .collect();
    out.extend(file.iter().map(|l| Mark {
        at: l.at,
        cluster_key: l.cluster_key.clone(),
        change: l.change,
        source: HistorySource::LessonsFile,
    }));
    out.sort_by_key(|m| m.at);
    out
}

// ---------------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------------

/// The settings a partner fixes before their baseline week. Printed in every
/// output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub window_days: u32,
    /// Clusters whose start is before this are left out.
    pub since: Option<DateTime<Utc>>,
    /// Events with `pain` below this are not counted.
    pub min_pain: f32,
    /// Only events from these harnesses count; empty means all.
    pub harnesses: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            window_days: DEFAULT_WINDOW_DAYS,
            since: None,
            min_pain: 0.0,
            harnesses: Vec::new(),
        }
    }
}

/// Which group a row belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    /// The cluster got a lesson.
    Lesson,
    /// The cluster was promoted and never got a lesson.
    Comparison,
}

/// One cluster's numbers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub cluster_key: String,
    pub group: Group,
    /// Lesson start, or first promotion for a comparison cluster.
    pub t0: DateTime<Utc>,
    pub history: HistorySource,
    pub before_count: u64,
    pub after_count: u64,
    pub before_days: f64,
    pub after_days: f64,
    pub before_per_week: f64,
    pub after_per_week: f64,
    /// Percent change of the weekly rate; `None` when the before rate is 0.
    pub change_pct: Option<f64>,
    /// `false` when the after window is too short to count.
    pub in_headline: bool,
}

/// Summed counts over a group's headline rows.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Pool {
    pub clusters: usize,
    pub before_count: u64,
    pub after_count: u64,
    pub before_days: f64,
    pub after_days: f64,
    pub before_per_week: f64,
    pub after_per_week: f64,
    pub change_pct: Option<f64>,
}

/// The number that goes in the pitch.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Headline {
    pub lesson_change_pct: Option<f64>,
    pub comparison_change_pct: Option<f64>,
    /// Lesson change minus comparison change, in percentage points.
    pub difference_points: Option<f64>,
}

/// Why a cluster is not a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExclusionReason {
    /// The store shows the cluster's lesson or promotion but no record of when
    /// it started.
    HistoryUnknown,
    /// The cluster started before `--since`.
    BeforeSince,
    /// A promoted cluster inside or above a lesson cluster, so its events
    /// would be counted twice.
    OverlapsLessonCluster,
}

impl ExclusionReason {
    /// Words for the human output.
    #[must_use]
    pub fn as_words(self) -> &'static str {
        match self {
            Self::HistoryUnknown => "history unknown",
            Self::BeforeSince => "started before --since",
            Self::OverlapsLessonCluster => "overlaps a lesson cluster",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Exclusion {
    pub cluster_key: String,
    pub reason: ExclusionReason,
}

/// The whole report: `--json` prints it, `--share` prints [`to_share`] of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub schema_version: String,
    pub generated_at: DateTime<Utc>,
    pub dreamd_version: String,
    /// The project directory's name. `None` in the share file.
    pub project: Option<String>,
    pub settings: Settings,
    pub lesson_clusters: Vec<Row>,
    pub comparison_clusters: Vec<Row>,
    pub pooled_lesson: Pool,
    pub pooled_comparison: Pool,
    pub headline: Headline,
    pub excluded: Vec<Exclusion>,
    /// Whether `.agent/.dreamd/report/lessons.jsonl` exists with a line.
    pub history_file: bool,
    /// Whether any history came from git.
    pub history_git: bool,
    /// The holdout pilot's comparison (DMD-146), when a pilot exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holdout: Option<HoldoutReport>,
}

/// One arm of a holdout pilot, summed over its clusters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HoldoutArm {
    pub arm: Arm,
    pub clusters: usize,
    /// Events in the arm's clusters after each one's assignment, inside the
    /// window and the pilot.
    pub repeats: u64,
    /// Days each cluster was observed for, summed.
    pub cluster_days: f64,
    /// `repeats` per 7 cluster-days.
    pub repeats_per_cluster_week: f64,
    /// Sessions at risk of a repeat. `None` until events carry a session
    /// (DMD-105, DMD-87).
    pub at_risk_sessions: Option<u64>,
    /// Rough tokens of the arm's lessons that agents are served now: bytes
    /// over 4. A held lesson is not served, so the held arm's is 0 while the
    /// pilot runs.
    pub served_lesson_tokens: u64,
}

/// One assigned cluster. Listed only once the pilot has ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HoldoutCluster {
    pub cluster_key: String,
    pub arm: Arm,
    pub stratum: String,
    pub assigned_at: DateTime<Utc>,
    pub repeats: u64,
    pub cluster_days: f64,
}

/// `dreamd report`'s holdout section (DMD-146).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HoldoutReport {
    pub started_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    /// Whether the pilot is still running at `generated_at`.
    pub running: bool,
    /// The commitment recorded before the pilot started.
    pub seed_sha256: String,
    pub on: HoldoutArm,
    pub held: HoldoutArm,
    /// `on.repeats_per_cluster_week / held.repeats_per_cluster_week`; `None`
    /// when the held rate is 0.
    pub rate_ratio: Option<f64>,
    /// Every event in the store during the pilot, both arms and the rest.
    pub pilot_events: u64,
    /// Clusters whose first event falls inside the pilot.
    pub pilot_new_clusters: usize,
    /// Every stratum with an assignment.
    pub strata: Vec<String>,
    /// Held-back clusters the comparison group leaves out while the pilot
    /// runs, so the report does not show which patterns are held.
    pub held_unlisted: usize,
    /// Each assigned cluster; empty while the pilot runs.
    pub clusters: Vec<HoldoutCluster>,
}

/// What [`compute`] reads, already loaded.
#[derive(Debug, Clone, Default)]
pub struct Inputs {
    pub events: Vec<AgentLearning>,
    pub marks: Vec<Mark>,
    /// The live `LESSONS.md` clusters, one per section (DMD-145).
    pub current_lessons: BTreeSet<String>,
    /// The live `recurrence_counts.json` keys.
    pub current_promoted: BTreeSet<String>,
    pub now: DateTime<Utc>,
    pub project: Option<String>,
    /// The holdout pilot, when one exists (DMD-146).
    pub holdout: Option<HoldoutInputs>,
}

/// What the holdout section reads.
#[derive(Debug, Clone)]
pub struct HoldoutInputs {
    pub pilot: Pilot,
    pub assignments: Vec<Assignment>,
    /// Bytes of each served lesson section in `semantic/LESSONS.md`, by
    /// cluster.
    pub served_bytes: BTreeMap<String, usize>,
}

/// Whether `key` is `cluster` or below it (`cluster::...`).
pub(crate) fn in_cluster(key: &str, cluster: &str) -> bool {
    key == cluster
        || key
            .strip_prefix(cluster)
            .is_some_and(|rest| rest.starts_with("::") && rest.len() > 2)
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn per_week(count: u64, days: f64) -> f64 {
    if days <= 0.0 {
        0.0
    } else {
        count as f64 * 7.0 / days
    }
}

fn change_pct(before: f64, after: f64) -> Option<f64> {
    (before > 0.0).then(|| (after - before) / before * 100.0)
}

/// Read everything the report needs from `root`. Takes no lock.
pub fn load(root: &AgentRoot, now: DateTime<Utc>) -> io::Result<Inputs> {
    let events = load_events(root)?;
    let file = read_history(root)?;
    let git = match git_marks(root, &events) {
        Ok(marks) => marks,
        Err(e) => {
            tracing::warn!(error = %e, "dreamd report: git history unreadable; using the history file only");
            Vec::new()
        }
    };
    let marks = merge_marks(&file, &git);
    let lessons_bytes = match fs::read(root.lessons_md()) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let current_lessons = lesson_clusters(lessons_bytes.as_deref());
    let holdout = match holdout::read_pilot(root)? {
        None => None,
        Some(pilot) => Some(HoldoutInputs {
            pilot,
            assignments: holdout::read_assignments(root)?,
            served_bytes: section_bytes(lessons_bytes.as_deref()),
        }),
    };
    let current_promoted = match fs::read(root.semantic_dir().join("recurrence_counts.json")) {
        Ok(b) => sidecar_keys(Some(&b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
        Err(e) => return Err(e),
    };
    let project = root
        .project_root()
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
    Ok(Inputs {
        events,
        marks,
        current_lessons,
        current_promoted,
        now,
        project,
        holdout,
    })
}

/// The rendered size of each section of a `LESSONS.md`, by cluster.
fn section_bytes(bytes: Option<&[u8]>) -> BTreeMap<String, usize> {
    bytes
        .and_then(|b| std::str::from_utf8(b).ok())
        .and_then(|text| lessons::parse_lessons_doc(text).ok())
        .map(|doc| {
            doc.sections
                .iter()
                .map(|s| (s.cluster_key.clone(), lessons::render_lessons_file(s).len()))
                .collect()
        })
        .unwrap_or_default()
}

/// [`load`] then [`compute`].
pub fn build(root: &AgentRoot, settings: &Settings, now: DateTime<Utc>) -> io::Result<Report> {
    Ok(compute(&load(root, now)?, settings))
}

/// The report over `inputs`. Pure.
#[must_use]
pub fn compute(inputs: &Inputs, settings: &Settings) -> Report {
    let window = settings.window_days as i64 * DAY_SEC;
    let min_after = MIN_AFTER_DAYS.min(settings.window_days) as f64;
    let now = inputs.now;

    // Lesson exposure per cluster: the first start and the next end after it.
    // First promotion per cluster.
    let mut first_start: BTreeMap<String, (DateTime<Utc>, HistorySource)> = BTreeMap::new();
    let mut first_end: BTreeMap<String, DateTime<Utc>> = BTreeMap::new();
    let mut open: BTreeSet<String> = BTreeSet::new();
    let mut orphan_end: BTreeSet<String> = BTreeSet::new();
    let mut first_promoted: BTreeMap<String, (DateTime<Utc>, HistorySource)> = BTreeMap::new();
    for mark in &inputs.marks {
        let key = &mark.cluster_key;
        match mark.change {
            Change::Started => {
                if open.insert(key.clone()) {
                    first_start
                        .entry(key.clone())
                        .or_insert((mark.at, mark.source));
                }
            }
            Change::Ended => {
                if open.remove(key) {
                    if first_start.contains_key(key) {
                        first_end.entry(key.clone()).or_insert(mark.at);
                    }
                } else if !first_start.contains_key(key) {
                    orphan_end.insert(key.clone());
                }
            }
            Change::Promoted => {
                first_promoted
                    .entry(key.clone())
                    .or_insert((mark.at, mark.source));
            }
        }
    }

    let events: Vec<(&str, DateTime<Utc>)> = inputs
        .events
        .iter()
        .filter(|e| e.pain >= settings.min_pain)
        .filter(|e| settings.harnesses.is_empty() || settings.harnesses.contains(&e.source_harness))
        .map(|e| (e.skill_action.as_str(), e.timestamp))
        .collect();
    let count = |cluster: &str, from: DateTime<Utc>, to: DateTime<Utc>| -> u64 {
        events
            .iter()
            .filter(|(k, t)| *t >= from && *t < to && in_cluster(k, cluster))
            .count() as u64
    };

    let mut excluded: BTreeMap<String, ExclusionReason> = BTreeMap::new();
    let row = |key: &str, group, t0: DateTime<Utc>, source, after_end: DateTime<Utc>| {
        let before_start = t0 - chrono::Duration::seconds(window);
        let after_end = after_end.max(t0);
        let before_count = count(key, before_start, t0);
        let after_count = count(key, t0, after_end);
        let before_days = settings.window_days as f64;
        let after_days = (after_end - t0).num_seconds() as f64 / DAY_SEC as f64;
        let b = per_week(before_count, before_days);
        let a = per_week(after_count, after_days);
        Row {
            cluster_key: key.to_string(),
            group,
            t0,
            history: source,
            before_count,
            after_count,
            before_days: round2(before_days),
            after_days: round2(after_days),
            before_per_week: round2(b),
            after_per_week: round2(a),
            change_pct: change_pct(b, a).map(round2),
            in_headline: after_days >= min_after,
        }
    };

    let mut lesson_rows = Vec::new();
    for (key, (t0, source)) in &first_start {
        if settings.since.is_some_and(|s| *t0 < s) {
            excluded.insert(key.clone(), ExclusionReason::BeforeSince);
            continue;
        }
        let mut end = *t0 + chrono::Duration::seconds(window);
        if let Some(e) = first_end.get(key) {
            end = end.min(*e);
        }
        end = end.min(now);
        lesson_rows.push(row(key, Group::Lesson, *t0, *source, end));
    }
    let lesson_keys: Vec<String> = first_start.keys().cloned().collect();

    // The live lesson, and lessons that ended with no known start, have no
    // usable history.
    for key in inputs.current_lessons.iter().chain(orphan_end.iter()) {
        if !first_start.contains_key(key) {
            excluded.insert(key.clone(), ExclusionReason::HistoryUnknown);
        }
    }

    // DMD-146: while a pilot runs, held-back clusters are not listed, so the
    // report does not show which patterns are held.
    let hidden: BTreeSet<&str> = match &inputs.holdout {
        Some(h) if h.pilot.is_active(now) => h
            .assignments
            .iter()
            .filter(|a| a.arm == Arm::Held)
            .map(|a| a.cluster_key.as_str())
            .collect(),
        _ => BTreeSet::new(),
    };
    let mut comparison_rows = Vec::new();
    for (key, (t0, source)) in &first_promoted {
        if first_start.contains_key(key)
            || excluded.contains_key(key)
            || hidden.contains(key.as_str())
        {
            continue;
        }
        if lesson_keys
            .iter()
            .any(|l| in_cluster(key, l) || in_cluster(l, key))
        {
            excluded.insert(key.clone(), ExclusionReason::OverlapsLessonCluster);
            continue;
        }
        if settings.since.is_some_and(|s| *t0 < s) {
            excluded.insert(key.clone(), ExclusionReason::BeforeSince);
            continue;
        }
        let end = (*t0 + chrono::Duration::seconds(window)).min(now);
        comparison_rows.push(row(key, Group::Comparison, *t0, *source, end));
    }
    for key in &inputs.current_promoted {
        if !first_promoted.contains_key(key)
            && !first_start.contains_key(key)
            && !excluded.contains_key(key)
            && !hidden.contains(key.as_str())
        {
            excluded.insert(key.clone(), ExclusionReason::HistoryUnknown);
        }
    }

    let pooled_lesson = pool(&lesson_rows);
    let pooled_comparison = pool(&comparison_rows);
    let difference_points = match (pooled_lesson.change_pct, pooled_comparison.change_pct) {
        (Some(l), Some(c)) => Some(round2(l - c)),
        _ => None,
    };
    let headline = Headline {
        lesson_change_pct: pooled_lesson.change_pct,
        comparison_change_pct: pooled_comparison.change_pct,
        difference_points,
    };
    let history_git = inputs.marks.iter().any(|m| m.source == HistorySource::Git);
    let history_file = inputs
        .marks
        .iter()
        .any(|m| m.source == HistorySource::LessonsFile);

    let holdout = inputs
        .holdout
        .as_ref()
        .map(|h| holdout_report(h, &events, settings, now, hidden.len()));
    Report {
        schema_version: if holdout.is_some() {
            REPORT_SCHEMA_VERSION_HOLDOUT
        } else {
            REPORT_SCHEMA_VERSION
        }
        .to_string(),
        generated_at: now,
        dreamd_version: env!("CARGO_PKG_VERSION").to_string(),
        project: inputs.project.clone(),
        settings: settings.clone(),
        lesson_clusters: lesson_rows,
        comparison_clusters: comparison_rows,
        pooled_lesson,
        pooled_comparison,
        headline,
        excluded: excluded
            .into_iter()
            .map(|(cluster_key, reason)| Exclusion {
                cluster_key,
                reason,
            })
            .collect(),
        history_file,
        history_git,
        holdout,
    }
}

/// The holdout section over the filtered `events`. Each assigned cluster is
/// observed from its assignment to the first of its window's end, the
/// pilot's end and `now`; its repeats are the events in it (or under it)
/// after the assignment and before that end. Pure.
fn holdout_report(
    h: &HoldoutInputs,
    events: &[(&str, DateTime<Utc>)],
    settings: &Settings,
    now: DateTime<Utc>,
    held_unlisted: usize,
) -> HoldoutReport {
    let window = chrono::Duration::days(i64::from(settings.window_days));
    let ends_at = h.pilot.ends_at();
    let running = h.pilot.is_active(now);
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut clusters = Vec::new();
    for a in &h.assignments {
        if !seen.insert(a.cluster_key.as_str()) {
            continue;
        }
        let end = (a.at + window).min(ends_at).min(now).max(a.at);
        let repeats = events
            .iter()
            .filter(|(k, t)| *t > a.at && *t < end && in_cluster(k, &a.cluster_key))
            .count() as u64;
        clusters.push(HoldoutCluster {
            cluster_key: a.cluster_key.clone(),
            arm: a.arm,
            stratum: a.stratum.clone(),
            assigned_at: a.at,
            repeats,
            cluster_days: round2(holdout::days_between(a.at, end)),
        });
    }
    let arm = |which: Arm| -> HoldoutArm {
        let rows: Vec<&HoldoutCluster> = clusters.iter().filter(|c| c.arm == which).collect();
        let repeats: u64 = rows.iter().map(|c| c.repeats).sum();
        let days: f64 = rows.iter().map(|c| c.cluster_days).sum();
        let served_bytes: usize = match which {
            Arm::On => rows
                .iter()
                .filter_map(|c| h.served_bytes.get(&c.cluster_key))
                .sum(),
            // After the pilot a held cluster can get a served lesson.
            Arm::Held if !running => rows
                .iter()
                .filter_map(|c| h.served_bytes.get(&c.cluster_key))
                .sum(),
            Arm::Held => 0,
        };
        HoldoutArm {
            arm: which,
            clusters: rows.len(),
            repeats,
            cluster_days: round2(days),
            repeats_per_cluster_week: round2(per_week(repeats, days)),
            at_risk_sessions: None,
            served_lesson_tokens: (served_bytes / 4) as u64,
        }
    };
    let on = arm(Arm::On);
    let held = arm(Arm::Held);
    let rate_ratio = (held.repeats_per_cluster_week > 0.0).then(|| {
        round2(per_week(on.repeats, on.cluster_days) / per_week(held.repeats, held.cluster_days))
    });

    let pilot_end = ends_at.min(now);
    let in_pilot = |t: DateTime<Utc>| t >= h.pilot.started_at && t < pilot_end;
    let pilot_events = events.iter().filter(|(_, t)| in_pilot(*t)).count() as u64;
    let mut first_seen: BTreeMap<&str, DateTime<Utc>> = BTreeMap::new();
    for (k, t) in events {
        first_seen
            .entry(k)
            .and_modify(|f| *f = (*f).min(*t))
            .or_insert(*t);
    }
    let pilot_new_clusters = first_seen.values().filter(|t| in_pilot(**t)).count();
    let strata: Vec<String> = clusters
        .iter()
        .map(|c| c.stratum.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    HoldoutReport {
        started_at: h.pilot.started_at,
        ends_at,
        running,
        seed_sha256: h.pilot.seed_sha256.clone(),
        on,
        held,
        rate_ratio,
        pilot_events,
        pilot_new_clusters,
        strata,
        held_unlisted,
        clusters: if running { Vec::new() } else { clusters },
    }
}

/// Summed counts over the rows that count toward the headline.
fn pool(rows: &[Row]) -> Pool {
    let rows: Vec<&Row> = rows.iter().filter(|r| r.in_headline).collect();
    let before_count: u64 = rows.iter().map(|r| r.before_count).sum();
    let after_count: u64 = rows.iter().map(|r| r.after_count).sum();
    let before_days: f64 = rows.iter().map(|r| r.before_days).sum();
    let after_days: f64 = rows.iter().map(|r| r.after_days).sum();
    let b = per_week(before_count, before_days);
    let a = per_week(after_count, after_days);
    Pool {
        clusters: rows.len(),
        before_count,
        after_count,
        before_days: round2(before_days),
        after_days: round2(after_days),
        before_per_week: round2(b),
        after_per_week: round2(a),
        change_pct: if rows.is_empty() {
            None
        } else {
            change_pct(b, a).map(round2)
        },
    }
}

// ---------------------------------------------------------------------------
// The share file
// ---------------------------------------------------------------------------

/// HMAC-SHA256 (RFC 2104) of `msg` under `key`.
#[must_use]
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let inner = Sha256::new()
        .chain_update(ipad)
        .chain_update(msg)
        .finalize();
    Sha256::new()
        .chain_update(opad)
        .chain_update(inner)
        .finalize()
        .into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The hashed form of `key` in the share file: `hmac:` and 64 hex digits.
#[must_use]
pub fn share_key(salt: &[u8], key: &str) -> String {
    format!("hmac:{}", hex(&hmac_sha256(salt, key.as_bytes())))
}

/// `report` with every cluster key replaced by [`share_key`], every harness
/// name hashed the same way, and the project name removed.
#[must_use]
pub fn to_share(report: &Report, salt: &[u8]) -> Report {
    let mut out = report.clone();
    out.project = None;
    for row in out
        .lesson_clusters
        .iter_mut()
        .chain(out.comparison_clusters.iter_mut())
    {
        row.cluster_key = share_key(salt, &row.cluster_key);
    }
    for ex in &mut out.excluded {
        ex.cluster_key = share_key(salt, &ex.cluster_key);
    }
    if let Some(h) = &mut out.holdout {
        for c in &mut h.clusters {
            c.cluster_key = share_key(salt, &c.cluster_key);
        }
    }
    out.settings.harnesses = out
        .settings
        .harnesses
        .iter()
        .map(|h| share_key(salt, h))
        .collect();
    out
}

/// The salt at [`salt_path`], made from 32 bytes `fill` writes when absent.
/// Created with `create_new` (mode 0600 on Unix), so two first runs agree on
/// one salt. The only file `dreamd report` ever writes.
pub fn load_or_create_salt(
    root: &AgentRoot,
    fill: impl FnOnce(&mut [u8]) -> io::Result<()>,
) -> io::Result<Vec<u8>> {
    use std::io::Write;

    let path = salt_path(root);
    match fs::read(&path) {
        Ok(salt) if !salt.is_empty() => return Ok(salt),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is empty", path.display()),
            ))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    fs::create_dir_all(report_dir(root))?;
    let mut salt = vec![0u8; 32];
    fill(&mut salt)?;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(&path) {
        Ok(mut file) => {
            file.write_all(&salt)?;
            file.sync_all()?;
            Ok(salt)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => fs::read(&path),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests;

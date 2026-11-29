//! Holdout pilot for `dreamd report` (DMD-146).
//!
//! During a pilot, each cluster that a dream cycle selects for a lesson for
//! the first time is assigned at random, 1:1, to one of two arms:
//!
//! - **on**: the lesson is written to `semantic/LESSONS.md` as usual, so it is
//!   indexed and served;
//! - **held**: the lesson is generated the same way but written to
//!   `.agent/.dreamd/holdout/LESSONS.md`, which nothing indexes, serves or
//!   commits to git, until the pilot ends.
//!
//! The report then compares repeats between the arms. Both arms live through
//! the same weeks, models and people, which is the point of randomizing.
//!
//! Three files live in `.agent/.dreamd/holdout/`:
//!
//! - `pilot.json` (`holdout-pilot/1.0`): when the pilot started, how many
//!   days it runs, the 32-byte seed, the seed's SHA-256 (the commitment a
//!   partner records before the pilot starts) and the clusters that already
//!   had a lesson, which are never assigned. Written once by [`start`].
//! - `assignments.jsonl` (`holdout-assignment/1.0`): one line per assigned
//!   cluster: when, its stratum and its arm. Appended inside the dream
//!   cycle's stage, so it commits with `LESSONS.md` or not at all.
//! - `LESSONS.md`: the held lessons, one section per cluster, in the same
//!   format as `semantic/LESSONS.md` (DMD-145).
//!
//! Assignment is permuted blocks of two within a stratum: the stratum's
//! `2b`-th and `2b+1`-th clusters get one arm each, and which comes first is
//! one bit of HMAC-SHA256 under the seed. So the arms stay 1:1 within every
//! stratum, and the same seed and order give the same arms.
//!
//! The stratum is the cluster's frequency tier at assignment: its events in
//! the 28 days before, `1-3`, `4-9` or `10+`. The study design also stratifies
//! by team and failure class. A store is one team. Failure classes need the
//! capture in DMD-105 and DMD-87, so until then every cluster is one class,
//! and a repeat is a new event in the same cluster, as DMD-127 counts it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::episodic::RawLine;
use crate::forget::LessonEffect;
use crate::layout::AgentRoot;
use crate::lessons::{self, LessonsDoc};
use crate::plan::{self, CyclePlan, LessonsChange};
use crate::report;
use crate::stage::Stage;

/// `schema_version` of `pilot.json`.
pub const PILOT_SCHEMA_VERSION: &str = "holdout-pilot/1.0";
/// `schema_version` of every line in `assignments.jsonl`.
pub const ASSIGNMENT_SCHEMA_VERSION: &str = "holdout-assignment/1.0";
/// How long a pilot runs when `--days` is not given.
pub const DEFAULT_PILOT_DAYS: u32 = 28;
/// The longest pilot `start` accepts.
pub const MAX_PILOT_DAYS: u32 = 365;
/// The days before assignment whose events set the frequency tier.
pub const TIER_WINDOW_DAYS: i64 = 28;
/// Domain separation for the assignment HMAC.
const ASSIGN_DOMAIN: &str = "dreamd-holdout/1";
const DAY_SEC: i64 = 86_400;

/// `.agent/.dreamd/holdout/`.
#[must_use]
pub fn holdout_dir(root: &AgentRoot) -> PathBuf {
    root.dreamd_dir().join("holdout")
}

/// `.agent/.dreamd/holdout/pilot.json`.
#[must_use]
pub fn pilot_path(root: &AgentRoot) -> PathBuf {
    holdout_dir(root).join("pilot.json")
}

/// `.agent/.dreamd/holdout/assignments.jsonl`.
#[must_use]
pub fn assignments_path(root: &AgentRoot) -> PathBuf {
    holdout_dir(root).join("assignments.jsonl")
}

/// `.agent/.dreamd/holdout/LESSONS.md`: the held lessons.
#[must_use]
pub fn held_lessons_path(root: &AgentRoot) -> PathBuf {
    holdout_dir(root).join("LESSONS.md")
}

/// `pilot.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pilot {
    pub schema_version: String,
    pub started_at: DateTime<Utc>,
    pub days: u32,
    /// The 32-byte seed, as 64 hex digits.
    pub seed: String,
    /// SHA-256 of the 32 seed bytes, as 64 hex digits: the commitment.
    pub seed_sha256: String,
    /// Clusters that had a lesson when the pilot started. They keep it and
    /// are never assigned.
    pub prior_lesson_clusters: Vec<String>,
}

impl Pilot {
    /// When the pilot ends: `started_at` plus `days`.
    #[must_use]
    pub fn ends_at(&self) -> DateTime<Utc> {
        self.started_at + Duration::days(i64::from(self.days))
    }

    /// Whether `now` is inside the pilot.
    #[must_use]
    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        now >= self.started_at && now < self.ends_at()
    }

    /// The seed bytes, or `None` when `seed` is not 64 hex digits.
    #[must_use]
    pub fn seed_bytes(&self) -> Option<[u8; 32]> {
        parse_seed(&self.seed)
    }
}

/// Which arm a cluster is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arm {
    /// The lesson is served.
    On,
    /// The lesson is held back until the pilot ends.
    Held,
}

impl Arm {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Held => "held",
        }
    }
}

/// One line of `assignments.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    pub schema_version: String,
    pub at: DateTime<Utc>,
    pub cluster_key: String,
    pub stratum: String,
    pub arm: Arm,
}

#[derive(Debug, thiserror::Error)]
pub enum HoldoutError {
    #[error("a holdout pilot already exists ({0}); it started {1}")]
    AlreadyStarted(String, String),
    #[error("--days must be from 1 to {MAX_PILOT_DAYS}")]
    BadDays,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// The frequency tier of a cluster with `count` events in the
/// [`TIER_WINDOW_DAYS`] before assignment.
#[must_use]
pub fn stratum_for(count: usize) -> String {
    let tier = match count {
        0..=3 => "1-3",
        4..=9 => "4-9",
        _ => "10+",
    };
    format!("freq={tier}")
}

/// The arm of the `k`-th cluster (from 0) assigned in `stratum`. Pure.
#[must_use]
pub fn arm_for(seed: &[u8; 32], stratum: &str, k: usize) -> Arm {
    let block = k / 2;
    let msg = format!("{ASSIGN_DOMAIN}|{stratum}|{block}");
    let first_held = report::hmac_sha256(seed, msg.as_bytes())[0] & 1 == 1;
    let second = k % 2 == 1;
    if first_held != second {
        Arm::Held
    } else {
        Arm::On
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_seed(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Parse a seed given as 64 hex digits.
pub fn parse_seed_arg(s: &str) -> Result<[u8; 32], String> {
    parse_seed(s.trim()).ok_or_else(|| "the seed must be 64 hex digits (32 bytes)".to_string())
}

/// SHA-256 of `seed`, as 64 hex digits.
#[must_use]
pub fn seed_commitment(seed: &[u8; 32]) -> String {
    hex(&Sha256::digest(seed))
}

fn parse_pilot(bytes: &[u8], path: &std::path::Path) -> io::Result<Pilot> {
    let pilot: Pilot = serde_json::from_slice(bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not valid: {e}", path.display()),
        )
    })?;
    if pilot.seed_bytes().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is not valid: the seed is not 64 hex digits",
                path.display()
            ),
        ));
    }
    Ok(pilot)
}

/// Read `pilot.json`. Absent is `None`; a file that does not parse is
/// `InvalidData`.
pub fn read_pilot(root: &AgentRoot) -> io::Result<Option<Pilot>> {
    let path = pilot_path(root);
    match fs::read(&path) {
        Ok(bytes) => parse_pilot(&bytes, &path).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn parse_assignments(bytes: &[u8]) -> Vec<Assignment> {
    bytes
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_slice::<Assignment>(line).ok())
        .collect()
}

/// Read `assignments.jsonl`. Absent is empty; a line that does not parse is
/// skipped.
pub fn read_assignments(root: &AgentRoot) -> io::Result<Vec<Assignment>> {
    match fs::read(assignments_path(root)) {
        Ok(bytes) => Ok(parse_assignments(&bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Start a pilot: write `pilot.json` with `seed`, refusing when one exists.
/// The clusters with a lesson now, or with a `started` line in the lesson
/// history, are recorded so they are never assigned.
pub fn start(
    root: &AgentRoot,
    now: DateTime<Utc>,
    days: u32,
    seed: [u8; 32],
) -> Result<Pilot, HoldoutError> {
    use std::io::Write;

    if days == 0 || days > MAX_PILOT_DAYS {
        return Err(HoldoutError::BadDays);
    }
    if let Some(existing) = read_pilot(root)? {
        return Err(HoldoutError::AlreadyStarted(
            pilot_path(root).display().to_string(),
            existing.started_at.format("%Y-%m-%d").to_string(),
        ));
    }
    let inputs = report::load(root, now)?;
    let mut prior: BTreeSet<String> = inputs.current_lessons.clone();
    prior.extend(
        inputs
            .marks
            .iter()
            .filter(|m| m.change == report::Change::Started)
            .map(|m| m.cluster_key.clone()),
    );
    let pilot = Pilot {
        schema_version: PILOT_SCHEMA_VERSION.to_string(),
        started_at: now,
        days,
        seed: hex(&seed),
        seed_sha256: seed_commitment(&seed),
        prior_lesson_clusters: prior.into_iter().collect(),
    };
    let json = serde_json::to_string_pretty(&pilot).map_err(io::Error::other)?;

    let path = pilot_path(root);
    fs::create_dir_all(holdout_dir(root))?;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = match opts.open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let existing = read_pilot(root)?;
            return Err(HoldoutError::AlreadyStarted(
                path.display().to_string(),
                existing
                    .map(|p| p.started_at.format("%Y-%m-%d").to_string())
                    .unwrap_or_default(),
            ));
        }
        Err(e) => return Err(e.into()),
    };
    file.write_all(json.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(pilot)
}

/// The events of `raw` in `cluster` (or under it) in the
/// [`TIER_WINDOW_DAYS`] before `now`.
fn recent_count(raw: &[RawLine], cluster: &str, now: DateTime<Utc>) -> usize {
    let from = now - Duration::days(TIER_WINDOW_DAYS);
    raw.iter()
        .filter_map(|l| l.parsed.as_ref())
        .filter(|e| e.timestamp >= from && e.timestamp < now)
        .filter(|e| report::in_cluster(&e.skill_action, cluster))
        .count()
}

/// What [`route`] decided for one dream cycle. Pure output.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Routing {
    /// The sections that stay in `semantic/LESSONS.md`.
    pub served: LessonsDoc,
    /// The sections held back this cycle.
    pub held: LessonsDoc,
    /// The assignments this cycle adds, in section order.
    pub new: Vec<Assignment>,
}

/// Split `doc` between the arms. A cluster in `pilot.prior_lesson_clusters`
/// is served and not assigned; an assigned cluster keeps its arm; any other
/// cluster is assigned now, its stratum from `raw`. Pure.
#[must_use]
pub fn route(
    pilot: &Pilot,
    seed: &[u8; 32],
    assignments: &[Assignment],
    doc: &LessonsDoc,
    raw: &[RawLine],
    now: DateTime<Utc>,
) -> Routing {
    let mut arms: BTreeMap<&str, Arm> = BTreeMap::new();
    let mut per_stratum: BTreeMap<String, usize> = BTreeMap::new();
    for a in assignments {
        if arms.insert(a.cluster_key.as_str(), a.arm).is_none() {
            *per_stratum.entry(a.stratum.clone()).or_default() += 1;
        }
    }
    let prior: BTreeSet<&str> = pilot
        .prior_lesson_clusters
        .iter()
        .map(String::as_str)
        .collect();

    let mut out = Routing::default();
    for section in &doc.sections {
        let key = section.cluster_key.as_str();
        let arm = if prior.contains(key) {
            Arm::On
        } else if let Some(arm) = arms.get(key) {
            *arm
        } else {
            let stratum = stratum_for(recent_count(raw, key, now));
            let k = per_stratum.entry(stratum.clone()).or_default();
            let arm = arm_for(seed, &stratum, *k);
            *k += 1;
            out.new.push(Assignment {
                schema_version: ASSIGNMENT_SCHEMA_VERSION.to_string(),
                at: now,
                cluster_key: key.to_string(),
                stratum,
                arm,
            });
            arm
        };
        match arm {
            Arm::On => out.served.sections.push(section.clone()),
            Arm::Held => out.held.sections.push(section.clone()),
        }
    }
    out
}

/// `prior` with each section of `held` put in place of the section for the
/// same cluster, or added at the end. Held lessons stay until a forget
/// removes them, so the pilot keeps every lesson it held back. Pure.
#[must_use]
pub fn merge_held(prior: &LessonsDoc, held: &LessonsDoc) -> LessonsDoc {
    let mut out = prior.clone();
    for section in &held.sections {
        match out
            .sections
            .iter_mut()
            .find(|s| s.cluster_key == section.cluster_key)
        {
            Some(slot) => *slot = section.clone(),
            None => out.sections.push(section.clone()),
        }
    }
    out
}

fn read_doc(stage: &Stage, path: &std::path::Path) -> io::Result<Option<LessonsDoc>> {
    match stage.read(path)? {
        None => Ok(None),
        Some(bytes) => {
            let text = String::from_utf8(bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            lessons::parse_lessons_doc(&text).map(Some)
        }
    }
}

/// Inside a dream cycle's stage, before the lesson history and
/// [`Stage::apply_plan`]: when a pilot is running, move the held sections of
/// `plan`'s lesson out of `semantic/LESSONS.md` into the held file, and
/// append the cycle's new assignments. Pins and ledger edges stay as the plan
/// made them, so a held lesson's events are kept and traced like a served
/// one's. Does nothing outside a pilot or when the plan writes no lesson.
pub(crate) fn stage_route(
    stage: &mut Stage,
    plan: &mut CyclePlan,
    raw: &[RawLine],
    now_sec: i64,
) -> io::Result<()> {
    let LessonsChange::Write(doc) = &plan.lessons else {
        return Ok(());
    };
    let root = stage.agent_root().clone();
    let pilot_file = pilot_path(&root);
    let Some(pilot_bytes) = stage.read(&pilot_file)? else {
        return Ok(());
    };
    let pilot = parse_pilot(&pilot_bytes, &pilot_file)?;
    let now = DateTime::from_timestamp(now_sec, 0).unwrap_or(DateTime::UNIX_EPOCH);
    if !pilot.is_active(now) {
        return Ok(());
    }
    let Some(seed) = pilot.seed_bytes() else {
        return Ok(());
    };
    let log_path = assignments_path(&root);
    let log_bytes = stage.read(&log_path)?.unwrap_or_default();
    let assignments = parse_assignments(&log_bytes);
    let routing = route(&pilot, &seed, &assignments, doc, raw, now);

    if !routing.held.sections.is_empty() {
        let held_path = held_lessons_path(&root);
        let prior = read_doc(stage, &held_path)?.unwrap_or_default();
        let merged = merge_held(&prior, &routing.held);
        stage.put(&held_path, lessons::render_lessons_doc(&merged).as_bytes())?;
    }
    if !routing.new.is_empty() {
        let mut bytes = log_bytes;
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        for a in &routing.new {
            let json = serde_json::to_string(a).map_err(io::Error::other)?;
            bytes.extend_from_slice(json.as_bytes());
            bytes.push(b'\n');
        }
        stage.put(&log_path, &bytes)?;
    }
    if routing.held.sections.is_empty() {
        return Ok(());
    }
    plan.lessons = if !routing.served.sections.is_empty() {
        LessonsChange::Write(routing.served)
    } else if stage.read(&root.lessons_md())?.is_some() {
        LessonsChange::Unlink
    } else {
        LessonsChange::Keep
    };
    Ok(())
}

/// Inside a forget's stage: apply the same per-section rule as
/// `semantic/LESSONS.md` (DRM-114, DMD-145) to the held file, so a held
/// lesson never keeps a forgotten event. Returns what it did to the held
/// file.
pub(crate) fn stage_forget(
    stage: &mut Stage,
    id: &str,
    skill_action: Option<&str>,
    now_sec: i64,
) -> io::Result<LessonEffect> {
    let path = held_lessons_path(stage.agent_root());
    let Some(doc) = read_doc(stage, &path)? else {
        return Ok(LessonEffect::Untouched);
    };
    let (effect, kept) = plan::forget_in_doc(&doc, id, skill_action, now_sec);
    match effect {
        LessonEffect::Untouched => {}
        _ if kept.sections.is_empty() => stage.unlink(&path)?,
        _ => stage.put(&path, lessons::render_lessons_doc(&kept).as_bytes())?,
    }
    Ok(effect)
}

/// The held lessons as they are now. Absent is an empty doc.
pub fn read_held(root: &AgentRoot) -> io::Result<LessonsDoc> {
    match lessons::read_lessons_doc(&held_lessons_path(root)) {
        Ok(doc) => Ok(doc),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(LessonsDoc::default()),
        Err(e) => Err(e),
    }
}

/// How many days of `[from, to)`, as a fraction.
#[must_use]
pub fn days_between(from: DateTime<Utc>, to: DateTime<Utc>) -> f64 {
    ((to - from).num_seconds().max(0)) as f64 / DAY_SEC as f64
}

#[cfg(test)]
mod tests;

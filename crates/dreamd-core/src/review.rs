//! The opt-in review of lessons (DMD-129): a lesson whose trust label is
//! below a project's threshold is held for review instead of promoted.
//!
//! Off by default. With `trust.review = "off"` nothing here runs during a
//! dream cycle, and the cycle writes exactly what it wrote before. A team
//! switches it on per project with `trust.review = "on"` and sets the
//! threshold with `trust.review_min` (default `legacy`, so only `unknown`
//! lessons are held). See [`crate::config::TrustConfig`].
//!
//! Labels and the review never refuse a write. Only the promotion of a
//! lesson into `semantic/LESSONS.md` is held, and only while the review is
//! on.
//!
//! Each candidate lesson a cycle writes is keyed by its lesson id (`lsn_` +
//! exemplar id) and the SHA-256 of its body ([`body_sha256`]). Its label is
//! the DMD-251 join over the sources the cycle used
//! ([`crate::trust::TrustIndex::trust_of_candidate`]). The states:
//!
//! | From | Event | To |
//! | -- | -- | -- |
//! | Candidate | Label at or above the threshold | Promoted |
//! | Candidate | Label below the threshold | Held for review |
//! | Held | Next cycle, same body, a different label | Stays held; `label_changed` |
//! | Held | Next cycle, a new body | Stays held: `superseded`, then `held` for the new body |
//! | Held | A source is forgotten | `withdrawn`; the held file is removed |
//! | Held | A person releases it ([`release`]) | Promoted, with a signed endorsement for that body |
//! | Held | A person rejects it ([`reject`]) | Rejected, final for that body |
//! | Candidate | Same lesson and body as a valid endorsement | Promoted, whatever its label |
//! | Candidate | Same lesson and body as a rejection | Not promoted and not held again |
//!
//! A rising label never releases a held lesson by itself, and neither does a
//! new body: only a person does, with `dreamd review release`. The
//! endorsement is the `released` line itself, signed with the provenance key
//! (DMD-38). It records a person's decision for that exact body and does
//! not change the lesson's label. Any edit to the body gives a new body hash,
//! which the endorsement does not cover, so the next cycle holds it again.
//! A `released` line whose signature does not verify endorses nothing; doctor
//! counts it as `unsigned_release`.
//!
//! Held lessons live in `.agent/held/<lesson id>.md`, one file each, in the
//! `LESSONS.md` section format, outside `.dreamd/` so git tracks them and a
//! review can happen in a pull request. They are not indexed and not
//! served. Every decision appends a line to `provenance/review.jsonl`
//! (`review/1.0`), staged with the cycle or forget that made it, so it
//! commits with that cycle or not at all, under the writer lock. Each stored
//! root (`provenance-root/1.3`) covers a prefix of it, as it covers
//! `labels.jsonl` and `removals.jsonl`. The lines hold ids, hashes and
//! labels, never a lesson body.
//!
//! Note for 2.0: this is the first consumer of the one-gate design (DMD-36).
//! Once that gate exists, the hold should route through it. There is no gate
//! code yet.
//!
//! Naming: this is not [`crate::dream_cycle::LessonHold`], which is DRM-115's
//! "lesson kept" when `LESSONS.md` was edited outside a cycle. The review's
//! types are [`Held`] and [`ReviewLine`].

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::labels::{self, Label};
use crate::layout::AgentRoot;
use crate::lessons::{self, LessonsDoc, LessonsFile};
use crate::plan::{CyclePlan, LessonsChange};
use crate::provenance::{self, LessonInput};
use crate::stage::Stage;

/// The review decisions' file name under `provenance/`.
pub const REVIEW_FILE_NAME: &str = "review.jsonl";

/// The `schema_version` of every line this writer appends.
pub const REVIEW_SCHEMA_VERSION: &str = "review/1.0";

/// A decision on one lesson, or one cycle's summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Decision {
    /// The lesson was held for review: its label was below the threshold,
    /// or it already had an open hold and the cycle wrote a new body.
    Held,
    /// The lesson was promoted at or above the threshold. Written when the
    /// body or label differs from the last `promoted` line for the lesson.
    Promoted,
    /// A held lesson's label differs from its last recorded label. It stays
    /// held.
    LabelChanged,
    /// A held body was replaced by a new body for the same lesson, which is
    /// held in its place.
    Superseded,
    /// A source of the held lesson was forgotten. The held file is removed.
    Withdrawn,
    /// One dream cycle's summary: how many candidates it promoted and held.
    Cycle,
    /// A person released the held lesson (`dreamd review release`). The
    /// line is signed: it is the endorsement for that body.
    Released,
    /// A person rejected the held lesson (`dreamd review reject`). Final for
    /// that body.
    Rejected,
}

impl Decision {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Promoted => "promoted",
            Self::LabelChanged => "label_changed",
            Self::Superseded => "superseded",
            Self::Withdrawn => "withdrawn",
            Self::Cycle => "cycle",
            Self::Released => "released",
            Self::Rejected => "rejected",
        }
    }
}

/// One line of `review.jsonl`. Field order is the key order on the wire.
/// Lenient on read: an unknown key or decision from a newer dreamd is kept
/// as data and ignored by the state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReviewLine {
    pub schema_version: String,
    /// RFC 3339 UTC.
    pub at: String,
    /// A [`Decision`] name.
    pub decision: String,
    /// The lesson's `lsn_` id. Absent on a `cycle` line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lesson_id: Option<String>,
    /// SHA-256 of the lesson's body ([`body_sha256`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster_key: Option<String>,
    /// The lesson's computed label at the decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<u32>,
    /// The threshold in force (`trust.review_min`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_min: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_rank: Option<u32>,
    /// The dream cycle's id (`cyc_`), from its `lesson_input` edges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_id: Option<String>,
    /// `withdrawn`: the forgotten event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// `cycle`: candidates promoted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted: Option<u64>,
    /// `cycle`: candidates held (new holds and holds that stayed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<u64>,
    /// `released` and `rejected`: why, in the person's words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// `released` (required) and `rejected` (when the key loaded): the
    /// provenance key's signature over the line without this key. Always
    /// the last key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<crate::signing::Signature>,
}

impl ReviewLine {
    fn new(decision: Decision, at: &str) -> Self {
        Self {
            schema_version: REVIEW_SCHEMA_VERSION.to_owned(),
            at: at.to_owned(),
            decision: decision.as_str().to_owned(),
            ..Self::default()
        }
    }

    fn lesson(mut self, lesson_id: &str, body: &str, cluster_key: &str) -> Self {
        self.lesson_id = Some(lesson_id.to_owned());
        self.body_sha256 = Some(body.to_owned());
        self.cluster_key = Some(cluster_key.to_owned());
        self
    }

    fn labelled(mut self, label: Label, min: Label) -> Self {
        self.label = Some(label.as_str().to_owned());
        self.rank = Some(label.rank());
        self.review_min = Some(min.as_str().to_owned());
        self.min_rank = Some(min.rank());
        self
    }

    fn label(&self) -> Label {
        Label::from_stored(self.label.as_deref(), self.rank)
    }
}

/// The lesson id of a section: `lsn_` + its exemplar's id.
#[must_use]
pub fn lesson_id(section: &LessonsFile) -> Option<String> {
    section.lessons.first().map(|l| format!("lsn_{}", l.id))
}

/// SHA-256 of a section's body, 64 lowercase hex: its cluster key and each
/// lesson's id and text, not its time, prompt version or citations. Any edit
/// to the text gives a new hash.
#[must_use]
pub fn body_sha256(section: &LessonsFile) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"dreamd-lesson-body/1\n");
    hasher.update(section.cluster_key.as_bytes());
    hasher.update([0u8]);
    for lesson in &section.lessons {
        hasher.update(lesson.id.as_bytes());
        hasher.update([0u8]);
        hasher.update(lesson.content.as_bytes());
        hasher.update([0u8]);
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `.agent/held/<lesson id>.md`.
#[must_use]
pub fn held_path(root: &AgentRoot, lesson_id: &str) -> PathBuf {
    root.held_dir().join(format!("{lesson_id}.md"))
}

/// An open hold: a lesson held for review and not yet released, rejected,
/// superseded or withdrawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub lesson_id: String,
    pub body_sha256: String,
    pub cluster_key: String,
    /// When it was held.
    pub at: String,
    /// The label it was held at.
    pub held_label: Label,
    /// Its last recorded label (the held label, or a later `label_changed`).
    pub label: Label,
    /// The threshold it was held under.
    pub review_min: Label,
}

/// The last `cycle` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleSummary {
    pub at: String,
    pub cycle_id: Option<String>,
    pub promoted: u64,
    pub held: u64,
}

/// What `review.jsonl` adds up to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReviewState {
    /// Open holds, by lesson id.
    pub open: BTreeMap<String, Held>,
    /// The last `promoted` line per lesson: (body, label).
    promoted: BTreeMap<String, (String, Label)>,
    /// (lesson id, body) of every `released` line whose signature verifies.
    pub endorsed: BTreeSet<(String, String)>,
    /// (lesson id, body) of every `rejected` line.
    pub rejected: BTreeSet<(String, String)>,
    /// 1-based numbers of `released` lines with no signature, or one that
    /// does not verify. Such a line ends the hold but endorses nothing.
    pub unsigned_releases: Vec<u64>,
    /// Lines per decision name, every name seen.
    pub counts: BTreeMap<String, u64>,
    pub last_cycle: Option<CycleSummary>,
    /// 1-based numbers of lines that do not parse.
    pub corrupt_lines: Vec<u64>,
    /// Complete lines read.
    pub lines: u64,
}

impl ReviewState {
    /// Replay `bytes` (the file's contents). An unterminated last line is a
    /// torn write and is not read.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut state = Self::default();
        let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        for (idx, raw) in bytes[..end].split(|b| *b == b'\n').enumerate() {
            if raw.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            state.lines += 1;
            match serde_json::from_slice::<ReviewLine>(raw) {
                Ok(line) if line.schema_version.starts_with("review/1.") => {
                    if line.decision == Decision::Released.as_str() {
                        let valid = matches!(
                            crate::signing::check_object(raw),
                            crate::signing::Check::Valid { .. }
                        );
                        if valid {
                            state.endorsed.insert((
                                line.lesson_id.clone().unwrap_or_default(),
                                line.body_sha256.clone().unwrap_or_default(),
                            ));
                        } else {
                            state.unsigned_releases.push(idx as u64 + 1);
                        }
                    }
                    state.apply(&line);
                }
                _ => state.corrupt_lines.push(idx as u64 + 1),
            }
        }
        state
    }

    fn apply(&mut self, line: &ReviewLine) {
        *self.counts.entry(line.decision.clone()).or_default() += 1;
        let id = line.lesson_id.clone().unwrap_or_default();
        let body = line.body_sha256.clone().unwrap_or_default();
        match line.decision.as_str() {
            "held" => {
                self.open.insert(
                    id.clone(),
                    Held {
                        lesson_id: id,
                        body_sha256: body,
                        cluster_key: line.cluster_key.clone().unwrap_or_default(),
                        at: line.at.clone(),
                        held_label: line.label(),
                        label: line.label(),
                        review_min: Label::from_stored(line.review_min.as_deref(), line.min_rank),
                    },
                );
            }
            "label_changed" => {
                if let Some(held) = self.open.get_mut(&id) {
                    if held.body_sha256 == body {
                        held.label = line.label();
                    }
                }
            }
            "promoted" => {
                self.promoted.insert(id, (body, line.label()));
            }
            "rejected" => {
                if self.open.get(&id).is_some_and(|h| h.body_sha256 == body) {
                    self.open.remove(&id);
                }
                self.rejected.insert((id, body));
            }
            "cycle" => {
                self.last_cycle = Some(CycleSummary {
                    at: line.at.clone(),
                    cycle_id: line.cycle_id.clone(),
                    promoted: line.promoted.unwrap_or(0),
                    held: line.held.unwrap_or(0),
                });
            }
            // Every other decision on a lesson ends its hold for that body:
            // superseded, withdrawn and released.
            _ => {
                if self.open.get(&id).is_some_and(|h| h.body_sha256 == body) {
                    self.open.remove(&id);
                }
            }
        }
    }

    /// Lines with decision `name`.
    #[must_use]
    pub fn count(&self, name: &str) -> u64 {
        self.counts.get(name).copied().unwrap_or(0)
    }
}

/// Read `review.jsonl`. Absent is empty.
pub fn read_state(root: &AgentRoot) -> io::Result<ReviewState> {
    Ok(ReviewState::from_bytes(&provenance::read_or_empty(
        &root.provenance_review(),
    )?))
}

/// The `withheld` object on a recall response: how many lessons are held
/// for review now and so are not served. Held lessons are never indexed, so
/// the count is every open hold in the project, not only those that match
/// the query. Field order is the key order on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Withheld {
    pub count: u64,
    /// Always [`WITHHELD_REASON`] here. DMD-130's `min_trust` filter reuses
    /// the shape with its own reason.
    pub reason: String,
}

/// `withheld.reason` for lessons held for review.
pub const WITHHELD_REASON: &str = "held_for_review";

/// The `withheld` object for a recall over `root`'s project: `Some` while
/// the review is on (count 0 included) or while any lesson is held; `None`
/// otherwise, so a project that never switched the review on gets the same
/// recall body as before. Never fails a recall: an unreadable
/// `review.jsonl` counts 0 with a warning.
#[must_use]
pub fn withheld(root: &AgentRoot) -> Option<Withheld> {
    let on = crate::config::load_config(root.project_root())
        .map(|c| c.trust.review_on())
        .unwrap_or(false);
    if !on && !root.held_dir().is_dir() {
        return None;
    }
    let count = match read_state(root) {
        Ok(state) => state.open.len() as u64,
        Err(e) => {
            tracing::warn!(error = %e, "recall: review.jsonl could not be read; withheld counts 0");
            0
        }
    };
    if !on && count == 0 {
        return None;
    }
    Some(Withheld {
        count,
        reason: WITHHELD_REASON.to_owned(),
    })
}

/// One candidate as [`route`] sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub section: LessonsFile,
    pub lesson_id: String,
    pub body_sha256: String,
    pub label: Label,
}

/// What [`route`] decided for one dream cycle. Pure output.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Routing {
    /// The sections promoted into `semantic/LESSONS.md`, in order.
    pub served: LessonsDoc,
    /// Held files to write: (lesson id, section). A hold that stays with the
    /// same body is not rewritten.
    pub write: Vec<(String, LessonsFile)>,
    /// Lines to append, in order.
    pub lines: Vec<ReviewLine>,
    pub promoted: u64,
    pub held: u64,
    /// Candidates left out because a person rejected that body.
    pub rejected: u64,
}

/// Decide each candidate (see the module's state table). Pure.
#[must_use]
pub fn route(
    state: &ReviewState,
    candidates: &[Candidate],
    min: Label,
    at: &str,
    cycle_id: Option<&str>,
) -> Routing {
    let mut out = Routing::default();
    let line = |d: Decision, c: &Candidate| {
        let mut l = ReviewLine::new(d, at)
            .lesson(&c.lesson_id, &c.body_sha256, &c.section.cluster_key)
            .labelled(c.label, min);
        l.cycle_id = cycle_id.map(str::to_owned);
        l
    };
    for c in candidates {
        match state.open.get(&c.lesson_id) {
            Some(held) if held.body_sha256 == c.body_sha256 => {
                // A rising (or falling) label never releases a hold.
                if c.label != held.label {
                    out.lines.push(line(Decision::LabelChanged, c));
                }
                out.held += 1;
            }
            Some(held) => {
                // A new body for a held lesson stays held: only a person
                // releases a lesson.
                let mut gone = ReviewLine::new(Decision::Superseded, at)
                    .lesson(&held.lesson_id, &held.body_sha256, &held.cluster_key)
                    .labelled(held.label, min);
                gone.cycle_id = cycle_id.map(str::to_owned);
                out.lines.push(gone);
                out.lines.push(line(Decision::Held, c));
                out.write.push((c.lesson_id.clone(), c.section.clone()));
                out.held += 1;
            }
            None if state
                .rejected
                .contains(&(c.lesson_id.clone(), c.body_sha256.clone())) =>
            {
                // Rejected is final for that body: not promoted, not held
                // again, and no new line.
                out.rejected += 1;
            }
            None if c.label >= min
                || state
                    .endorsed
                    .contains(&(c.lesson_id.clone(), c.body_sha256.clone())) =>
            {
                let seen = state.promoted.get(&c.lesson_id);
                if seen != Some(&(c.body_sha256.clone(), c.label)) {
                    out.lines.push(line(Decision::Promoted, c));
                }
                out.served.sections.push(c.section.clone());
                out.promoted += 1;
            }
            None => {
                out.lines.push(line(Decision::Held, c));
                out.write.push((c.lesson_id.clone(), c.section.clone()));
                out.held += 1;
            }
        }
    }
    if !candidates.is_empty() {
        let mut summary = ReviewLine::new(Decision::Cycle, at);
        summary.review_min = Some(min.as_str().to_owned());
        summary.min_rank = Some(min.rank());
        summary.cycle_id = cycle_id.map(str::to_owned);
        summary.promoted = Some(out.promoted);
        summary.held = Some(out.held);
        out.lines.push(summary);
    }
    out
}

/// `prior` with `lines` appended, one JSON line each.
fn appended(mut prior: Vec<u8>, lines: &[ReviewLine]) -> io::Result<Vec<u8>> {
    if !prior.is_empty() && !prior.ends_with(b"\n") {
        // A torn last line from a crash: complete lines only.
        let keep = prior.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        prior.truncate(keep);
    }
    for line in lines {
        let json = serde_json::to_vec(line).map_err(io::Error::other)?;
        prior.extend_from_slice(&json);
        prior.push(b'\n');
    }
    Ok(prior)
}

/// The project's `[trust]` config, or the default (review off) with a
/// warning when the config does not load. `dreamd dream` and `dreamd watch`
/// refuse to start on a config that does not load.
fn trust_config(root: &AgentRoot) -> crate::config::TrustConfig {
    match crate::config::load_config(root.project_root()) {
        Ok(c) => c.trust,
        Err(e) => {
            tracing::warn!(error = %e, "config load failed; the lesson review is off for this cycle");
            crate::config::TrustConfig::default()
        }
    }
}

/// Inside a dream cycle's stage, after the holdout split and before the
/// lesson history and [`Stage::apply_plan`]: with the review on, hold each
/// lesson of `plan` below the threshold, write its held file, append the
/// decisions to `review.jsonl`, and leave only the promoted sections in
/// `plan`'s `LESSONS.md`. Pins and ledger edges stay as the plan made them,
/// so a held lesson's events are kept and traced like a promoted one's.
/// Does nothing with the review off or when the plan writes no lesson.
pub(crate) fn stage_review(
    stage: &mut Stage,
    plan: &mut CyclePlan,
    now_sec: i64,
) -> io::Result<()> {
    let LessonsChange::Write(doc) = &plan.lessons else {
        return Ok(());
    };
    let root = stage.agent_root().clone();
    let config = trust_config(&root);
    if !config.review_on() {
        return Ok(());
    }
    let min = config.review_min.0;

    let index = crate::trust::TrustIndex::load(&root, now_sec)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let candidates: Vec<Candidate> = doc
        .sections
        .iter()
        .filter_map(|section| {
            let id = lesson_id(section)?;
            let sources = sources_in(&plan.inputs, &id);
            let label = index.trust_of_candidate(&id, &sources).label();
            Some(Candidate {
                body_sha256: body_sha256(section),
                section: section.clone(),
                lesson_id: id,
                label,
            })
        })
        .collect();

    let review_path = root.provenance_review();
    let prior = stage.read(&review_path)?.unwrap_or_default();
    let state = ReviewState::from_bytes(&prior);
    let cycle_id = plan.inputs.first().map(|i| i.cycle_id.clone());
    let routing = route(
        &state,
        &candidates,
        min,
        &labels::rfc3339(now_sec),
        cycle_id.as_deref(),
    );

    for (id, section) in &routing.write {
        stage.put(
            &held_path(&root, id),
            lessons::render_lessons_file(section).as_bytes(),
        )?;
    }
    if !routing.lines.is_empty() {
        stage.put(&review_path, &appended(prior, &routing.lines)?)?;
    }
    if routing.held == 0 && routing.rejected == 0 {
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

/// The `from` of every input edge to `lesson_id`, in order.
fn sources_in(inputs: &[LessonInput], lesson_id: &str) -> Vec<String> {
    inputs
        .iter()
        .filter(|i| i.to == lesson_id)
        .map(|i| i.from.clone())
        .collect()
}

/// Inside a forget's stage: withdraw every open hold that event `id` is a
/// source of (its held file's citations and lesson ids, or the latest
/// cycle's `lesson_input` edges to it). Removes each such held file and
/// appends a `withdrawn` line. Runs whether or not the review is on now, so
/// a held lesson never keeps a forgotten event. Returns the withdrawn
/// lesson ids.
pub(crate) fn stage_withdraw(stage: &mut Stage, id: &str, now_sec: i64) -> io::Result<Vec<String>> {
    let root = stage.agent_root().clone();
    let review_path = root.provenance_review();
    let prior = stage.read(&review_path)?.unwrap_or_default();
    let state = ReviewState::from_bytes(&prior);
    if state.open.is_empty() {
        return Ok(Vec::new());
    }
    let ledger = provenance::read_or_empty(&root.provenance_ledger())?;
    let inputs = provenance::lesson_sources(&ledger).latest_inputs;
    let at = labels::rfc3339(now_sec);

    let mut lines = Vec::new();
    let mut withdrawn = Vec::new();
    for held in state.open.values() {
        let path = held_path(&root, &held.lesson_id);
        let file = stage
            .read(&path)?
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|t| lessons::parse_lessons_file(&t).ok());
        let in_file = file.as_ref().is_some_and(|f| {
            f.citations.iter().any(|c| c == id) || f.lessons.iter().any(|l| l.id == id)
        });
        let in_inputs = inputs
            .get(&held.lesson_id)
            .is_some_and(|from| from.iter().any(|f| f == id));
        if !(in_file || in_inputs) {
            continue;
        }
        stage.unlink(&path)?;
        let mut line = ReviewLine::new(Decision::Withdrawn, &at).lesson(
            &held.lesson_id,
            &held.body_sha256,
            &held.cluster_key,
        );
        line.label = Some(held.label.as_str().to_owned());
        line.rank = Some(held.label.rank());
        line.source = Some(id.to_owned());
        lines.push(line);
        withdrawn.push(held.lesson_id.clone());
    }
    if !lines.is_empty() {
        stage.put(&review_path, &appended(prior, &lines)?)?;
    }
    Ok(withdrawn)
}

/// Why [`release`] or [`reject`] wrote nothing.
#[derive(Debug, thiserror::Error)]
pub enum ReviewError {
    /// No open hold has this lesson id.
    #[error("no lesson held for review has id {0}; `dreamd review list` shows the held lessons")]
    NotHeld(String),
    /// `--reason` was empty.
    #[error("a reason is required")]
    NoReason,
    /// The held file is gone.
    #[error("held file {0} is missing; restore it with git, or wait for the next dream cycle")]
    HeldFileMissing(PathBuf),
    /// The held file's body is not the body that was held. A decision
    /// covers only the exact body that was held.
    #[error(
        "held file {path} was edited since it was held (body sha256 {found}, held {held}); \
         a decision covers only the body that was held. Restore the file with git, or wait \
         for the next dream cycle to hold the new body"
    )]
    HeldFileChanged {
        path: PathBuf,
        held: String,
        found: String,
    },
    /// `semantic/LESSONS.md` does not parse, so the release cannot add to it.
    #[error("semantic/LESSONS.md does not parse ({0}); nothing written")]
    Lessons(io::Error),
    /// A dream cycle or forget is in progress.
    #[error("a dream cycle or forget is in progress; try again when it finishes")]
    InProgress,
    #[error(transparent)]
    Wal(#[from] crate::wal::WalError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// What [`release`] or [`reject`] recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    pub lesson_id: String,
    pub body_sha256: String,
    pub cluster_key: String,
    /// The lesson's label now. A decision never changes it.
    pub label: Label,
    /// The key id of the signature on the line, when it is signed.
    pub key_id: Option<String>,
}

/// `lsn_<id>`, whether or not `id` already has the prefix.
#[must_use]
pub fn normalize_lesson_id(id: &str) -> String {
    if id.starts_with("lsn_") {
        id.to_owned()
    } else {
        format!("lsn_{id}")
    }
}

/// The open hold `id` names and its held file, checked against the body
/// that was held.
fn open_hold(
    stage: &Stage,
    state: &ReviewState,
    id: &str,
) -> Result<(Held, LessonsFile), ReviewError> {
    let root = stage.agent_root();
    let held = state
        .open
        .get(id)
        .cloned()
        .ok_or_else(|| ReviewError::NotHeld(id.to_owned()))?;
    let path = held_path(root, id);
    let bytes = stage
        .read(&path)?
        .ok_or_else(|| ReviewError::HeldFileMissing(path.clone()))?;
    let section = String::from_utf8(bytes)
        .ok()
        .and_then(|t| lessons::parse_lessons_file(&t).ok());
    let found = section.as_ref().map(body_sha256).unwrap_or_default();
    match section {
        Some(section) if found == held.body_sha256 => Ok((held, section)),
        _ => Err(ReviewError::HeldFileChanged {
            path,
            held: held.body_sha256,
            found: if found.is_empty() {
                "unreadable".to_owned()
            } else {
                found
            },
        }),
    }
}

/// The lesson's label now: the DMD-251 join over the inputs of the latest
/// cycle that wrote it.
fn label_now(root: &AgentRoot, id: &str, now_sec: i64) -> Label {
    let ledger = provenance::read_or_empty(&root.provenance_ledger()).unwrap_or_default();
    let sources = provenance::lesson_sources(&ledger)
        .latest_inputs
        .remove(id)
        .unwrap_or_default();
    match crate::trust::TrustIndex::load(root, now_sec) {
        Ok(index) => index.trust_of_candidate(id, &sources).label(),
        Err(_) => Label::Unknown,
    }
}

/// One decision line, signed when `key` is given.
fn decision_line(
    decision: Decision,
    held: &Held,
    label: Label,
    min: Label,
    reason: &str,
    at: &str,
    key: Option<&crate::signing::ProvenanceKey>,
) -> io::Result<Vec<u8>> {
    let mut line = ReviewLine::new(decision, at)
        .lesson(&held.lesson_id, &held.body_sha256, &held.cluster_key)
        .labelled(label, min);
    line.reason = Some(reason.to_owned());
    let mut bytes = serde_json::to_vec(&line).map_err(io::Error::other)?;
    if let Some(key) = key {
        bytes = crate::signing::sign_object(key, &bytes);
    }
    bytes.push(b'\n');
    Ok(bytes)
}

/// `prior` (complete lines only) with `line` appended.
fn appended_raw(mut prior: Vec<u8>, line: &[u8]) -> Vec<u8> {
    if !prior.is_empty() && !prior.ends_with(b"\n") {
        let keep = prior.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        prior.truncate(keep);
    }
    prior.extend_from_slice(line);
    prior
}

/// Release held lesson `id` (`dreamd review release`): in one stage, add its
/// section to `semantic/LESSONS.md` (replacing a section for the same lesson
/// or cluster), remove its held file, append a lesson history `started`
/// line, and append a `released` line signed with `key`. The signed line is
/// the endorsement for that exact body: later cycles promote the same body
/// whatever its label, and hold any other body again. The label is not
/// changed.
///
/// The caller holds the project writer lock (`ledger` is its appender), has
/// checked that no daemon is live, and refreshes the index and the git
/// baseline after. Works whether or not the review is on now.
pub fn release(
    root: &AgentRoot,
    ledger: &provenance::Ledger,
    key: &crate::signing::ProvenanceKey,
    id: &str,
    reason: &str,
    now_sec: i64,
) -> Result<Decided, ReviewError> {
    decide(
        root,
        ledger,
        Some(key),
        Decision::Released,
        id,
        reason,
        now_sec,
    )
}

/// Reject held lesson `id` (`dreamd review reject`): in one stage, remove
/// its held file and append a `rejected` line, signed when `key` is given.
/// Final for that body: later cycles neither promote nor hold it again. A
/// new body for the lesson is a new candidate. Leaves `LESSONS.md` as it is.
pub fn reject(
    root: &AgentRoot,
    ledger: &provenance::Ledger,
    key: Option<&crate::signing::ProvenanceKey>,
    id: &str,
    reason: &str,
    now_sec: i64,
) -> Result<Decided, ReviewError> {
    decide(root, ledger, key, Decision::Rejected, id, reason, now_sec)
}

fn decide(
    root: &AgentRoot,
    ledger: &provenance::Ledger,
    key: Option<&crate::signing::ProvenanceKey>,
    decision: Decision,
    id: &str,
    reason: &str,
    now_sec: i64,
) -> Result<Decided, ReviewError> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(ReviewError::NoReason);
    }
    let id = normalize_lesson_id(id);
    // Checked before any stage opens, so a missing hold writes nothing.
    let state = read_state(root)?;
    if !state.open.contains_key(&id) {
        return Err(ReviewError::NotHeld(id));
    }
    if crate::wal::read_last_cycle_status(root)? == "in_progress" {
        return Err(ReviewError::InProgress);
    }
    let min = trust_config(root).review_min.0;
    let label = label_now(root, &id, now_sec);
    let at = labels::rfc3339(now_sec);
    crate::wal::stage_and_commit(
        root,
        crate::wal::CycleKind::Review,
        now_sec,
        ledger,
        |stage| -> Result<Decided, ReviewError> {
            let review_path = root.provenance_review();
            let prior = stage.read(&review_path)?.unwrap_or_default();
            let state = ReviewState::from_bytes(&prior);
            let (held, section) = open_hold(stage, &state, &id)?;

            if decision == Decision::Released {
                let lessons_md = root.lessons_md();
                let mut doc = match stage.read(&lessons_md)? {
                    Some(bytes) => {
                        let text = String::from_utf8(bytes).map_err(|e| {
                            ReviewError::Lessons(io::Error::new(io::ErrorKind::InvalidData, e))
                        })?;
                        lessons::parse_lessons_doc(&text).map_err(ReviewError::Lessons)?
                    }
                    None => LessonsDoc::default(),
                };
                let prior_keys: BTreeSet<String> =
                    doc.sections.iter().map(|s| s.cluster_key.clone()).collect();
                let at_index = doc.sections.iter().position(|s| {
                    s.cluster_key == section.cluster_key || lesson_id(s).as_deref() == Some(&*id)
                });
                doc.sections.retain(|s| {
                    s.cluster_key != section.cluster_key && lesson_id(s).as_deref() != Some(&*id)
                });
                let place = at_index
                    .unwrap_or(doc.sections.len())
                    .min(doc.sections.len());
                doc.sections.insert(place, section.clone());
                stage.put(&lessons_md, lessons::render_lessons_doc(&doc).as_bytes())?;

                let next_keys: BTreeSet<String> =
                    doc.sections.iter().map(|s| s.cluster_key.clone()).collect();
                let when = chrono::DateTime::from_timestamp(now_sec, 0)
                    .unwrap_or(chrono::DateTime::UNIX_EPOCH);
                let history = crate::report::history_lines(
                    &prior_keys,
                    &next_keys,
                    &BTreeSet::new(),
                    &BTreeSet::new(),
                    when,
                );
                if !history.is_empty() {
                    let path = crate::report::history_path(root);
                    let mut bytes = stage.read(&path)?.unwrap_or_default();
                    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
                        bytes.push(b'\n');
                    }
                    for line in &history {
                        bytes.extend_from_slice(
                            &serde_json::to_vec(line).map_err(io::Error::other)?,
                        );
                        bytes.push(b'\n');
                    }
                    stage.put(&path, &bytes)?;
                }
            }

            stage.unlink(&held_path(root, &id))?;
            let line = decision_line(decision, &held, label, min, reason, &at, key)?;
            stage.put(&review_path, &appended_raw(prior, &line))?;
            Ok(Decided {
                lesson_id: held.lesson_id.clone(),
                body_sha256: held.body_sha256.clone(),
                cluster_key: held.cluster_key.clone(),
                label,
                key_id: key.map(|k| crate::signing::key_id(k.public_key_hex())),
            })
        },
    )
}

#[cfg(test)]
mod tests;

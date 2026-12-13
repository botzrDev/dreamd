//! Trust labels computed at recall (DMD-251).
//!
//! A trust label says which channel a memory came through, never whether it
//! is true. The evidence for each event is recorded at append
//! ([`crate::labels`], DMD-250). This module computes the label of a recall
//! hit from that evidence and the ledger. Nothing here writes a file: a
//! label is computed on read, cached in memory, and never stored.
//!
//! - An event (`evt_` id, an index entry through its `index_doc` edge) reads
//!   its own label line while it is live, `unknown` when it has no line, and
//!   `unknown` with no sources once it has left the log.
//! - A lesson (`lsn_` + exemplar id) reads the lowest label among the live
//!   events it came from: the `lesson_input` edges of the latest cycle that
//!   wrote it plus the citations its `LESSONS.md` section names now. An
//!   input that is itself a lesson is joined the same way; a cycle among
//!   lesson inputs reads `unknown`. With no live source the label is
//!   `unknown`. `recurrence` edges carry a count, not content, and never
//!   count.
//! - A source that was forgotten caps the label at the label its signed
//!   removal record kept, and the hit is `stale`, until the next cycle writes
//!   the lesson again without it.
//!
//! The join is the minimum over ranks, so it is idempotent, commutative and
//! associative, and monotone: adding a source never raises a label.
//!
//! Shared memory (DMD-254, the DMD-37 source rules) adds three facts per hit,
//! computed from the same inputs. None of them refuses or hides anything.
//!
//! - **Observers.** An event's observer is the registered client id when its
//!   label line's client MAC checked `ok`. Otherwise it is `local` (a
//!   same-user channel the daemon checks, the daemon itself, or a migrated
//!   event) or `unknown` (no label line, or a line whose label is `unknown`).
//!   Never the caller's `source_harness`. A hit lists the distinct observers
//!   of the live events its label was computed over.
//! - **Depth.** An event is 0. A lesson is 1 plus the largest depth among the
//!   sources the join counts for it (the latest cycle's `lesson_input` edges
//!   and its current `LESSONS.md` citations). A lesson met again on its own
//!   chain adds nothing, so a cycle cannot loop.
//! - **Relayed.** When a registered client recalls a hit none of whose
//!   observers is itself, the hit reads `relayed: true` ([`Trust::for_caller`]).
//!   With no registered caller it is `false`.
//!
//! Once the 2.0 recall tiers exist (VERBATIM, CITED, REPORTED, INFERRED), a
//! relayed hit with no source of the caller's own is capped at REPORTED.
//! There is no tier code yet: until then `relayed` and `depth` carry that
//! meaning.
//!
//! [`TrustIndex::load`] reads the log, the ledger, the label lines, the
//! removal records and `LESSONS.md` once. [`cached`] keeps the last index per
//! project and rebuilds it only when one of those files changed size or
//! modification time, so a recall does five `stat` calls, not five reads.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use serde::Serialize;

use crate::episodic::{self, EpisodicError};
use crate::labels::{self, Label, LabelError};
use crate::layout::AgentRoot;
use crate::lessons;
use crate::provenance::{self, RemovalLine};

pub mod check;
pub mod filter;

/// A hit's computed trust: the `trust` object on every recall hit and blame
/// row. A snapshot: `computed_at` says when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Trust {
    /// The computed label's name.
    pub label: &'static str,
    /// Its rank: 0, 10, 20, 30 or 40.
    pub rank: u32,
    /// The source that set the label: the live event with the lowest label,
    /// or the forgotten event whose cap set it. `null` with no source.
    pub lowest_source: Option<String>,
    /// How many live events the label was computed over.
    pub sources: usize,
    /// The distinct observers of those live events, sorted: registered client
    /// ids, `local` or `unknown` (DMD-254). Empty with no live source.
    pub observers: Vec<String>,
    /// Steps of inference from an observation: 0 for an event, 1 plus the
    /// largest depth among its sources for a lesson (DMD-254).
    pub depth: u32,
    /// True when a registered client recalled this hit and none of its
    /// observers is that client (DMD-254). Always false with no registered
    /// caller. Report only: nothing is refused or hidden.
    pub relayed: bool,
    /// True while a forgotten source still caps the label, until the next
    /// cycle writes the lesson again.
    pub stale: bool,
    /// When the label was computed, RFC 3339 UTC to the second.
    pub computed_at: String,
}

impl Trust {
    /// The computed label.
    #[must_use]
    pub fn label(&self) -> Label {
        Label::from_name(self.label).unwrap_or(Label::Unknown)
    }

    /// This trust as `caller` sees it: `relayed` is true when `caller` (the
    /// id of a registered, active client) is not among the observers. With
    /// no caller it is false.
    ///
    /// Note for 2.0: once recall tiers exist, a relayed hit with no source of
    /// the caller's own is capped at REPORTED. No tier code exists yet.
    #[must_use]
    pub fn for_caller(mut self, caller: Option<&str>) -> Self {
        self.relayed = caller.is_some_and(|c| !self.observers.iter().any(|o| o == c));
        self
    }
}

/// The observer of an event with no client MAC that checked, on a channel
/// the daemon checks itself.
pub const OBSERVER_LOCAL: &str = "local";
/// The observer of an event with no label line, or whose label is `unknown`.
pub const OBSERVER_UNKNOWN: &str = "unknown";

/// The observer one label line names (see the module docs).
#[must_use]
pub fn observer_of(line: &labels::LabelLine) -> String {
    if line.client_check == Some(crate::clients::ClientCheck::Ok) {
        if let Some(id) = line.client_id.as_deref().filter(|id| !id.is_empty()) {
            return id.to_owned();
        }
    }
    if Label::from_stored(Some(&line.label), Some(line.rank)) == Label::Unknown {
        OBSERVER_UNKNOWN.to_owned()
    } else {
        OBSERVER_LOCAL.to_owned()
    }
}

/// The id of the active registered client `selector` (an id or a name) names
/// in `agent_root`'s store, or `None`. A revoked, unknown or unreadable
/// client reads `None`, so its recalls are never marked relayed.
#[must_use]
pub fn registered_caller(agent_root: &AgentRoot, selector: Option<&str>) -> Option<String> {
    let selector = selector.map(str::trim).filter(|s| !s.is_empty())?;
    crate::clients::find_active(agent_root, selector)
        .ok()
        .flatten()
        .map(|key| key.client_id)
}

/// Errors from reading what the join needs.
#[derive(Debug, thiserror::Error)]
pub enum TrustError {
    #[error("trust: {0}")]
    Io(#[from] std::io::Error),
    #[error("trust: {0}")]
    Labels(#[from] LabelError),
    #[error("trust: episodic log: {0}")]
    Episodic(#[from] EpisodicError),
}

/// Everything the join reads, loaded once.
#[derive(Debug)]
pub struct TrustIndex {
    computed_at: String,
    /// Event id → the lowest label any of its label lines names.
    labels: HashMap<String, Label>,
    /// Event id → the observer of the line that set its label: the lowest
    /// label, the first such line on a tie (DMD-254).
    observers: HashMap<String, String>,
    /// Ids of the records in `AGENT_LEARNINGS.jsonl`.
    live: HashSet<String>,
    /// Lesson `lsn_` id → the latest cycle's inputs.
    latest_inputs: HashMap<String, Vec<String>>,
    /// Lesson `lsn_` id → every event a `lesson_citation` edge names.
    ledger_citations: HashMap<String, Vec<String>>,
    /// Lesson `lsn_` id → the citations its `LESSONS.md` section names now.
    section_citations: HashMap<String, Vec<String>>,
    /// `LESSONS.md` exists but could not be read or parsed, so
    /// `section_citations` may be missing sources. Ordinary recall carries
    /// on; a minimum-trust filter drops every hit (DMD-130).
    lessons_unread: bool,
    /// Forgotten event id → the lowest cap its removal records keep.
    caps: HashMap<String, Label>,
    /// Computed answers, by id.
    memo: Mutex<HashMap<String, Trust>>,
}

/// The join over one lesson: the label, the source that set it, the live
/// events it covered, and whether a forgotten source capped it.
struct Joined {
    label: Label,
    lowest_source: Option<String>,
    events: BTreeSet<String>,
    stale: bool,
    /// A cycle among lesson inputs was met: the label reads `unknown`.
    cycle: bool,
    /// Steps of inference from an observation (DMD-254).
    depth: u32,
}

impl Joined {
    fn empty() -> Self {
        Self {
            label: Label::Daemon,
            lowest_source: None,
            events: BTreeSet::new(),
            stale: false,
            cycle: false,
            depth: 0,
        }
    }

    /// Lower to `label` from `source`. On a tie the smaller id wins, so the
    /// answer does not depend on the order sources are visited.
    fn lower(&mut self, label: Label, source: &str) {
        let replace = match &self.lowest_source {
            None => true,
            Some(current) => {
                label < self.label || (label == self.label && source < current.as_str())
            }
        };
        if replace {
            self.label = label;
            self.lowest_source = Some(source.to_owned());
        }
    }
}

impl TrustIndex {
    /// Whether every trust input was read. `false` when `LESSONS.md` exists
    /// but could not be read or parsed: lesson joins may miss a lower-trust
    /// citation, so a minimum-trust filter must not trust any hit.
    #[must_use]
    pub fn complete(&self) -> bool {
        !self.lessons_unread
    }

    /// Read the store's log, ledger, label lines, removal records and
    /// `LESSONS.md`. Missing files read as empty. `now_sec` stamps
    /// `computed_at`.
    pub fn load(agent_root: &AgentRoot, now_sec: i64) -> Result<Self, TrustError> {
        let mut labels_by_event: HashMap<String, Label> = HashMap::new();
        let mut observers: HashMap<String, String> = HashMap::new();
        for line in labels::read_label_lines(&agent_root.provenance_labels())? {
            let label = Label::from_stored(Some(&line.label), Some(line.rank));
            let lower = labels_by_event
                .get(&line.event_id)
                .is_none_or(|seen| label < *seen);
            if lower {
                observers.insert(line.event_id.clone(), observer_of(&line));
                labels_by_event.insert(line.event_id, label);
            }
        }

        let live = episodic::read_all(&agent_root.episodic_jsonl())?
            .into_iter()
            .map(|e| e.id.as_str().to_owned())
            .collect();

        let ledger = provenance::read_or_empty(&agent_root.provenance_ledger())?;
        let sources = provenance::lesson_sources(&ledger);

        let mut section_citations: HashMap<String, Vec<String>> = HashMap::new();
        let mut lessons_unread = false;
        match lessons::read_lessons_doc(&agent_root.lessons_md()) {
            Ok(doc) => {
                for section in &doc.sections {
                    if let Some(exemplar) = section.lessons.first() {
                        section_citations
                            .entry(format!("lsn_{}", exemplar.id))
                            .or_default()
                            .extend(section.citations.iter().cloned());
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => lessons_unread = true,
        }

        let mut caps: HashMap<String, Label> = HashMap::new();
        let removals = provenance::read_or_empty(&agent_root.provenance_removals())?;
        let end = removals
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1);
        for raw in removals[..end].split(|b| *b == b'\n') {
            let Ok(record) = serde_json::from_slice::<RemovalLine>(raw) else {
                continue;
            };
            // A `removal/1.0` record kept no cap: fall back to the event's
            // own label line, which the forget leaves in place.
            let cap = record.cap().unwrap_or_else(|| {
                labels_by_event
                    .get(&record.event_id)
                    .copied()
                    .unwrap_or(Label::Unknown)
            });
            caps.entry(record.event_id)
                .and_modify(|l| *l = (*l).min(cap))
                .or_insert(cap);
        }

        Ok(Self {
            computed_at: labels::rfc3339(now_sec),
            labels: labels_by_event,
            observers,
            live,
            latest_inputs: sources.latest_inputs,
            ledger_citations: sources.citations,
            section_citations,
            lessons_unread,
            caps,
            memo: Mutex::new(HashMap::new()),
        })
    }

    /// The trust of the hit with stored id `id`: an `lsn_` lesson id or an
    /// event id. An empty or unknown id reads `unknown` with no sources.
    #[must_use]
    pub fn trust_of(&self, id: &str) -> Trust {
        if let Some(hit) = self.memo.lock().expect("trust memo poisoned").get(id) {
            return hit.clone();
        }
        let trust = if id.starts_with("lsn_") {
            let mut path = Vec::new();
            let joined = self.join_lesson(id, &mut path);
            self.trust(joined)
        } else if self.live.contains(id) {
            let label = self.event_label(id);
            Trust {
                label: label.as_str(),
                rank: label.rank(),
                lowest_source: Some(id.to_owned()),
                sources: 1,
                observers: vec![self.event_observer(id).to_owned()],
                depth: 0,
                relayed: false,
                stale: false,
                computed_at: self.computed_at.clone(),
            }
        } else {
            self.trust(Joined::empty())
        };
        self.memo
            .lock()
            .expect("trust memo poisoned")
            .insert(id.to_owned(), trust.clone());
        trust
    }

    /// A live event's label: its lowest label line, or `unknown` when it has
    /// none.
    fn event_label(&self, id: &str) -> Label {
        self.labels.get(id).copied().unwrap_or(Label::Unknown)
    }

    /// A live event's observer: that of the line that set its label, or
    /// `unknown` when it has none (DMD-254).
    fn event_observer(&self, id: &str) -> &str {
        self.observers
            .get(id)
            .map_or(OBSERVER_UNKNOWN, String::as_str)
    }

    /// [`Self::trust_of`] as the registered client `caller` sees it: the same
    /// answer with `relayed` set ([`Trust::for_caller`]).
    #[must_use]
    pub fn trust_for(&self, id: &str, caller: Option<&str>) -> Trust {
        self.trust_of(id).for_caller(caller)
    }

    /// Every lesson `LESSONS.md` holds now, by `lsn_` id, sorted.
    #[must_use]
    pub fn current_lessons(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = self.section_citations.keys().map(String::as_str).collect();
        ids.sort_unstable();
        ids
    }

    fn trust(&self, joined: Joined) -> Trust {
        let (label, lowest_source) = if joined.cycle {
            (Label::Unknown, joined.lowest_source)
        } else if joined.events.is_empty() {
            // No live source: `unknown`. A stale cap still names its source.
            (
                Label::Unknown,
                joined.stale.then_some(joined.lowest_source).flatten(),
            )
        } else {
            (joined.label, joined.lowest_source)
        };
        let observers: BTreeSet<&str> = joined
            .events
            .iter()
            .map(|e| self.event_observer(e))
            .collect();
        Trust {
            label: label.as_str(),
            rank: label.rank(),
            lowest_source,
            sources: joined.events.len(),
            observers: observers.into_iter().map(str::to_owned).collect(),
            depth: joined.depth,
            relayed: false,
            stale: joined.stale,
            computed_at: self.computed_at.clone(),
        }
    }

    /// The trust of lesson `id` as a dream cycle is about to write it, from
    /// `sources`: the `lesson_input` edges the cycle plans for it, which
    /// already name its citations (DMD-129). The same join as
    /// [`Self::trust_of`], over those sources in place of the ones on disk.
    /// Not memoized: the answer is for one cycle's plan.
    #[must_use]
    pub fn trust_of_candidate(&self, id: &str, sources: &[String]) -> Trust {
        let mut path = Vec::new();
        let joined = self.join_sources(id, sources.iter(), Some(sources), &mut path);
        self.trust(joined)
    }

    /// The join over lesson `id`. `path` is the chain of lessons being
    /// joined; meeting one of them again is a cycle, which reads `unknown`.
    fn join_lesson(&self, id: &str, path: &mut Vec<String>) -> Joined {
        let inputs = self.latest_inputs.get(id);
        let cited = self.section_citations.get(id);
        let counted = inputs
            .into_iter()
            .flatten()
            .chain(cited.into_iter().flatten());
        // A forgotten source caps the label until the next cycle. With
        // `lesson_input` edges, the latest cycle's inputs are what the body
        // was written from; a lesson written before them falls back to every
        // citation the ledger records for it.
        let written_from = inputs.or_else(|| self.ledger_citations.get(id));
        self.join_sources(id, counted, written_from.map(Vec::as_slice), path)
    }

    /// The join over lesson `id` from the `counted` sources, capped by any
    /// forgotten source in `written_from`.
    fn join_sources<'s>(
        &self,
        id: &str,
        counted: impl Iterator<Item = &'s String>,
        written_from: Option<&[String]>,
        path: &mut Vec<String>,
    ) -> Joined {
        let mut joined = Joined::empty();
        if path.iter().any(|p| p == id) {
            joined.lower(Label::Unknown, id);
            joined.cycle = true;
            return joined;
        }
        path.push(id.to_owned());
        // DMD-254: 1 plus the deepest source. An event source is depth 0; a
        // lesson met again on this chain (a cycle) returns depth 0 and adds
        // nothing more.
        let mut deepest = 0u32;
        for source in counted {
            if source.starts_with("lsn_") {
                let inner = self.join_lesson(source, path);
                deepest = deepest.max(inner.depth);
                if let Some(lowest) = &inner.lowest_source {
                    if !inner.events.is_empty() || inner.stale || inner.cycle {
                        joined.lower(inner.label, lowest);
                    }
                }
                joined.stale |= inner.stale;
                joined.cycle |= inner.cycle;
                joined.events.extend(inner.events);
            } else if self.live.contains(source.as_str()) {
                joined.lower(self.event_label(source), source);
                joined.events.insert(source.clone());
            }
        }

        for source in written_from.into_iter().flatten() {
            if self.live.contains(source.as_str()) {
                continue;
            }
            if let Some(cap) = self.caps.get(source.as_str()) {
                joined.lower(*cap, source);
                joined.stale = true;
            }
        }

        joined.depth = deepest.saturating_add(1);
        path.pop();
        joined
    }
}

/// A file's size and modification time: the cache key part for one input.
type Stamp = Option<(u64, Option<SystemTime>)>;

fn stamp(path: &std::path::Path) -> Stamp {
    std::fs::metadata(path)
        .ok()
        .map(|m| (m.len(), m.modified().ok()))
}

fn stamps(agent_root: &AgentRoot) -> [Stamp; 5] {
    [
        stamp(&agent_root.episodic_jsonl()),
        stamp(&agent_root.provenance_ledger()),
        stamp(&agent_root.provenance_labels()),
        stamp(&agent_root.provenance_removals()),
        stamp(&agent_root.lessons_md()),
    ]
}

type Cache = Mutex<HashMap<PathBuf, ([Stamp; 5], Arc<TrustIndex>)>>;

fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The project's [`TrustIndex`], from memory while none of the files it
/// reads changed size or modification time, else loaded again. Never
/// writes a file.
pub fn cached(agent_root: &AgentRoot, now_sec: i64) -> Result<Arc<TrustIndex>, TrustError> {
    let key = agent_root.project_root().to_path_buf();
    let before = stamps(agent_root);
    if let Some((seen, index)) = cache().lock().expect("trust cache poisoned").get(&key) {
        if *seen == before {
            return Ok(Arc::clone(index));
        }
    }
    let index = Arc::new(TrustIndex::load(agent_root, now_sec)?);
    // Keep it only when nothing moved during the load.
    if stamps(agent_root) == before {
        cache()
            .lock()
            .expect("trust cache poisoned")
            .insert(key, (before, Arc::clone(&index)));
    }
    Ok(index)
}

#[cfg(test)]
mod tests;

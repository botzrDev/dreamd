//! `dreamd doctor --trust` (DMD-252): check the label lines and report what
//! the labels add up to. Read-only.
//!
//! Faults:
//!
//! - `labels_shorter`, `labels_changed`: a stored root covers bytes of
//!   `labels.jsonl` that are gone or no longer hash the same
//!   ([`provenance::verify_roots`]).
//! - `corrupt_label`: a line that does not parse, or whose rank is not its
//!   label's ([`labels::verify_labels_in`]).
//! - `unlabelled_event`: a live event with no label line.
//! - `edge_cycle`: a lesson on a cycle of lesson inputs. Every lesson on it
//!   reads `unknown` at recall.
//! - `counter_rollback`: a line whose client MAC checked `ok` carries a
//!   counter at or below an earlier `ok` line of the same client (DMD-253).
//!   The writer accepts only rising counters, so this means a hand edit.
//! - `review_shorter`, `review_changed`: a stored root covers bytes of
//!   `review.jsonl` that are gone or no longer hash the same (DMD-129).
//! - `corrupt_review`: a line of `review.jsonl` that does not parse.
//!
//! Report only: the `harness_mismatch` count (lines whose registered client
//! name differs from the claimed harness), the live events per label and
//! per channel, and the lessons whose live sources all come from one
//! observer (DMD-254): where one agent repeating itself can look like broad
//! support. A single-observer lesson is not a fault. And the opt-in lesson
//! review (DMD-129): whether it is on, its threshold, the lessons held now,
//! the released, rejected and withdrawn counts, and how many lessons the
//! last cycle promoted and held. A held lesson is not a fault.
//!
//! A clean check shows that the label lines the stored roots cover are the
//! ones the holder of the provenance key stored, unchanged since. It does
//! not show that the key holder was honest: a same-user process can read the
//! key, write new label lines and sign again.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::labels::{self, Label, LabelsReport};
use crate::layout::AgentRoot;
use crate::provenance::{self, RootFault, RootMismatch};

use super::{TrustError, TrustIndex};

/// What [`check`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustCheck {
    /// Stored roots whose covered label bytes are gone or changed.
    pub root_faults: Vec<RootFault>,
    /// Every label line, and the lines that are not label lines.
    pub labels: LabelsReport,
    /// Label lines the newest stored root covers. Lines after them are
    /// covered by the next dream cycle or forget.
    pub covered_lines: u64,
    /// Distinct events in the live log.
    pub live_events: usize,
    /// Live events with no label line, in id order.
    pub unlabelled: Vec<String>,
    /// Lessons on a cycle of lesson inputs, in id order.
    pub edge_cycles: Vec<String>,
    /// Label lines whose client counter is not above an earlier accepted
    /// one of the same client: `(labels line, client id)`, in file order.
    pub counter_rollback_lines: Vec<(u64, String)>,
    /// How many such lines.
    pub counter_rollbacks: u64,
    /// Label lines whose registered client name differs from the claimed
    /// harness.
    pub harness_mismatch: u64,
    /// Live events per label (lowest line per event; `unknown` when it has
    /// none), every label listed.
    pub by_label: BTreeMap<Label, u64>,
    /// Live events per channel of the line that set their label; `none` for
    /// an event with no line.
    pub by_channel: BTreeMap<String, u64>,
    /// Label lines of events no longer in the live log (forgotten or
    /// decayed). Kept on purpose; not a fault.
    pub lines_for_gone_events: u64,
    /// Lessons in `LESSONS.md` with at least one live source whose live
    /// sources all share one observer (DMD-254): `(lesson id, observer,
    /// sources)`, in lesson id order. Report only, never a fault.
    pub single_observer_lessons: Vec<SingleObserver>,
    /// What `review.jsonl` adds up to (DMD-129). Report only, except its
    /// corrupt lines.
    pub review: crate::review::ReviewState,
}

/// One lesson whose live sources all come from one observer (DMD-254).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleObserver {
    /// The lesson's `lsn_` id.
    pub lesson: String,
    /// The one observer: a registered client id, `local` or `unknown`.
    pub observer: String,
    /// How many live events the lesson rests on.
    pub sources: usize,
}

impl TrustCheck {
    /// How many faults the check found.
    #[must_use]
    pub fn faults(&self) -> usize {
        self.root_faults.len()
            + self.labels.corrupt_lines.len()
            + self.unlabelled.len()
            + self.edge_cycles.len()
            + usize::try_from(self.counter_rollbacks).unwrap_or(usize::MAX)
            + self.review.corrupt_lines.len()
            + self.review.unsigned_releases.len()
    }
}

/// Check the store's label lines (see the module docs). `now_sec` only
/// stamps the join it loads.
pub fn check(agent_root: &AgentRoot, now_sec: i64) -> Result<TrustCheck, TrustError> {
    let roots = provenance::verify_roots(agent_root)
        .map_err(|e| TrustError::Io(std::io::Error::other(e.to_string())))?;
    let root_faults: Vec<RootFault> = roots
        .faults
        .into_iter()
        .filter(|f| {
            matches!(
                f.reason,
                RootMismatch::LabelsShorter
                    | RootMismatch::LabelsChanged
                    | RootMismatch::ReviewShorter
                    | RootMismatch::ReviewChanged
            )
        })
        .collect();
    let covered_lines = roots.last.and_then(|l| l.labels_lines).unwrap_or(0);

    let report = labels::verify_labels_in(&agent_root.provenance_labels())?;
    let index = TrustIndex::load(agent_root, now_sec)?;

    // The line that sets each event's label: its lowest, the first on a tie.
    let mut setting: HashMap<&str, (Label, &str)> = HashMap::new();
    let mut lines_for_gone_events = 0u64;
    for entry in &report.entries {
        if !index.live.contains(&entry.event_id) {
            lines_for_gone_events += 1;
            continue;
        }
        setting
            .entry(entry.event_id.as_str())
            .and_modify(|(label, channel)| {
                if entry.label < *label {
                    *label = entry.label;
                    *channel = entry.channel.as_str();
                }
            })
            .or_insert((entry.label, entry.channel.as_str()));
    }

    let mut by_label: BTreeMap<Label, u64> = Label::ALL.iter().map(|l| (*l, 0)).collect();
    let mut by_channel: BTreeMap<String, u64> = BTreeMap::new();
    let mut unlabelled = Vec::new();
    let live: BTreeSet<&String> = index.live.iter().collect();
    for id in &live {
        let (label, channel) = match setting.get(id.as_str()) {
            Some((label, channel)) => (*label, *channel),
            None => {
                unlabelled.push((*id).clone());
                (Label::Unknown, "none")
            }
        };
        *by_label.entry(label).or_default() += 1;
        *by_channel.entry(channel.to_owned()).or_default() += 1;
    }

    // DMD-253: accepted client counters only rise, per client, in file order.
    let mut highest: HashMap<&str, u64> = HashMap::new();
    let mut rollbacks: Vec<(u64, String)> = Vec::new();
    for entry in &report.entries {
        if let Some((id, counter)) = &entry.client {
            match highest.get(id.as_str()) {
                Some(high) if counter <= high => rollbacks.push((entry.line, id.clone())),
                _ => {
                    highest.insert(id.as_str(), *counter);
                }
            }
        }
    }
    let harness_mismatch = report.entries.iter().filter(|e| e.harness_mismatch).count() as u64;

    // DMD-254: lessons resting on a single observer. Report only.
    let single_observer_lessons = index
        .current_lessons()
        .into_iter()
        .filter_map(|lesson| {
            let trust = index.trust_of(lesson);
            match trust.observers.as_slice() {
                [only] if trust.sources > 0 => Some(SingleObserver {
                    lesson: lesson.to_owned(),
                    observer: only.clone(),
                    sources: trust.sources,
                }),
                _ => None,
            }
        })
        .collect();

    Ok(TrustCheck {
        root_faults,
        covered_lines,
        live_events: live.len(),
        unlabelled,
        edge_cycles: lessons_on_cycles(&index),
        counter_rollbacks: rollbacks.len() as u64,
        counter_rollback_lines: rollbacks,
        harness_mismatch,
        by_label,
        by_channel,
        lines_for_gone_events,
        single_observer_lessons,
        review: crate::review::read_state(agent_root)?,
        labels: report,
    })
}

/// Every lesson that can reach itself through the lesson inputs the join
/// counts: the latest cycle's `lesson_input` edges and the citations its
/// `LESSONS.md` section names. The ledger refuses such an edge at append,
/// so a cycle means a hand edit.
fn lessons_on_cycles(index: &TrustIndex) -> Vec<String> {
    let mut graph: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (from, sources) in index
        .latest_inputs
        .iter()
        .chain(index.section_citations.iter())
    {
        let next = graph.entry(from.as_str()).or_default();
        next.extend(
            sources
                .iter()
                .filter(|s| s.starts_with("lsn_"))
                .map(String::as_str),
        );
    }
    let mut on_cycle = Vec::new();
    for start in graph.keys() {
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut stack: Vec<&str> = graph[start].iter().copied().collect();
        while let Some(node) = stack.pop() {
            if node == *start {
                on_cycle.push((*start).to_owned());
                break;
            }
            if seen.insert(node) {
                if let Some(next) = graph.get(node) {
                    stack.extend(next.iter().copied());
                }
            }
        }
    }
    on_cycle
}

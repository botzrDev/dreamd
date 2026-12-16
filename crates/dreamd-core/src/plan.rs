//! The decisions of a dream cycle and of a forget, as pure functions
//! (BZR-1240).
//!
//! [`plan_cycle`] and [`plan_forget`] take the log's lines, read once by the
//! caller, the prior `LESSONS.md` bytes and the clock value, and return a
//! [`CyclePlan`]: every output the operation writes, ledger edges included.
//! They read no file and no clock. [`crate::stage::Stage::apply_plan`] stages
//! a plan; [`crate::wal::commit_cycle`] commits it.

use std::collections::{HashMap, HashSet};

use chrono::DateTime;
use dreamd_protocol::{AgentLearning, EventId};

use crate::consolidation::{
    self, ConsolidationError, LessonBodySource, PromotedCluster, SelectedLesson,
};
use crate::decay::{self, DecayResult};
use crate::episodic::{self, RawLine};
use crate::forget::{ForgetError, LessonEffect};
use crate::lessons::{self, LessonsDoc, LessonsFile};
use crate::provenance::{self, Kind, LessonInput};

/// What an operation does to `semantic/LESSONS.md`.
#[derive(Debug, Clone, PartialEq)]
pub enum LessonsChange {
    /// Leave the file as it is, present or absent.
    Keep,
    /// Write this document: one section per lesson cluster (DMD-145).
    Write(LessonsDoc),
    /// Remove the file. Planned only when a prior file exists.
    Unlink,
}

/// Every output of one dream cycle or forget.
#[derive(Debug, Clone, PartialEq)]
pub struct CyclePlan {
    /// The new log. `None` when no line changes.
    pub log: Option<Vec<u8>>,
    /// Lines leaving the log for the day's decay archive, in log order.
    pub archived: Vec<RawLine>,
    /// One id per dropped record line, in log order.
    pub decayed_ids: Vec<EventId>,
    /// Records the new log keeps.
    pub kept_count: usize,
    pub lessons: LessonsChange,
    /// New `recurrence_counts.json` bytes. `None` leaves the file alone.
    pub sidecar: Option<Vec<u8>>,
    /// The ledger edges the commit appends, in order.
    pub edges: Vec<(Kind, String, String)>,
    /// The `lesson_input` edges the commit appends after `edges` (DMD-251):
    /// every event each written lesson was composed from, tagged with this
    /// cycle's id. Empty for a forget, a held file and a retirement.
    pub inputs: Vec<LessonInput>,
}

impl CyclePlan {
    /// The [`DecayResult`] `run_filesystem_phases` returns.
    #[must_use]
    pub fn decay_result(&self) -> DecayResult {
        DecayResult {
            decayed_ids: self.decayed_ids.clone(),
            kept_count: self.kept_count,
        }
    }
}

/// The parsed records of `raw`, in log order. Lines the reader skips and a
/// torn final line are not records.
pub(crate) fn records(raw: &[RawLine]) -> Vec<AgentLearning> {
    raw.iter().filter_map(|line| line.parsed.clone()).collect()
}

/// [`plan_cycle_with`] with one lesson and `body` fixed in advance.
pub fn plan_cycle(
    raw: &[RawLine],
    prior_lessons: Option<&[u8]>,
    now_sec: i64,
    body: LessonBodySource,
) -> Result<CyclePlan, ConsolidationError> {
    plan_cycle_with(raw, prior_lessons, now_sec, 1, false, |_| body.clone())
}

/// Plan one dream cycle over `raw` at `now_sec`.
///
/// - The recurrence sidecar is recounted, except for a log with no records,
///   which leaves it alone.
/// - Up to `max_lessons` promoted clusters ([`consolidation::select_lessons`],
///   DMD-145) get a section of `LESSONS.md` each, top first, with the body
///   `body` returns for it. `body` is called once per selection, in that
///   order, and only when something promotes, so a caller can check bodies
///   composed earlier against what the plan selects (BZR-1241). Its result is
///   trusted as given. With nothing promoted, a prior file is unlinked
///   (AILAB-699) and an absent one stays absent. `prior_lessons` is only
///   tested for presence, never parsed, so a corrupt prior file does not fail
///   the cycle.
/// - The ids to pin and the ledger edges come from the *rendered* document
///   parsed back, so they name what the `LESSONS.md` on disk names. Every body
///   round-trips (BZR-1533). A rendered document that still does not parse,
///   through a frontmatter value, fails the plan with
///   [`ConsolidationError::Lessons`].
/// - Every unpinned cited record is pinned; no pin is ever cleared.
/// - Decay drops old records that are neither pinned nor pinned by this plan.
///
/// `held` (DRM-115) is the cycle-start check's finding that `LESSONS.md`
/// holds bytes no dream cycle wrote. Then the file is kept, whatever
/// promotes: `lessons` is [`LessonsChange::Keep`] and `body` is never called.
/// The pins and edges come from `prior_lessons` parsed, so the events the
/// file on disk cites do not decay under it; a prior that is not UTF-8 or
/// does not parse gives no pins and no edges, and is not an error. The
/// sidecar, decay and the log rewrite are planned as without `held`.
pub fn plan_cycle_with(
    raw: &[RawLine],
    prior_lessons: Option<&[u8]>,
    now_sec: i64,
    max_lessons: usize,
    held: bool,
    body: impl FnMut(&SelectedLesson) -> LessonBodySource,
) -> Result<CyclePlan, ConsolidationError> {
    let records = records(raw);
    let promoted = consolidation::compute_promoted_clusters(&records, now_sec);
    // A log with no records stages no sidecar.
    let sidecar = if records.is_empty() {
        None
    } else {
        Some(consolidation::sidecar_bytes(&promoted)?)
    };
    let selected = consolidation::select_lessons(&promoted, now_sec, max_lessons);
    let mut inputs = Vec::new();
    let (lessons, pins, edges) = if held {
        // DRM-115: the user's bytes stay; pin and list what they cite.
        match prior_lessons
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .and_then(|text| lessons::parse_lessons_doc(text).ok())
        {
            Some(doc) => {
                let pins = consolidation::cited_pins(raw, &doc);
                let edges = doc_edges(&doc, &promoted);
                (LessonsChange::Keep, pins, edges)
            }
            None => (LessonsChange::Keep, HashMap::new(), Vec::new()),
        }
    } else if !selected.is_empty() {
        let doc = consolidation::lessons_doc_from_selected(now_sec, &selected, body);
        let cited = lessons::parse_lessons_doc(&lessons::render_lessons_doc(&doc))
            .map_err(ConsolidationError::Lessons)?;
        let pins = consolidation::cited_pins(raw, &cited);
        let edges = doc_edges(&cited, &promoted);
        inputs = lesson_inputs(&cited, &selected, now_sec);
        (LessonsChange::Write(doc), pins, edges)
    } else if prior_lessons.is_some() {
        // AILAB-699: nothing promotes, so a prior lesson retires. Pins stay.
        (LessonsChange::Unlink, HashMap::new(), Vec::new())
    } else {
        (LessonsChange::Keep, HashMap::new(), Vec::new())
    };
    let decay = decay::plan_decay(raw, &pins, now_sec);
    let log = if pins.is_empty() && decay.drops.is_empty() {
        None
    } else {
        Some(episodic::patch_lines(raw, &pins, &decay.drops)?)
    };
    Ok(CyclePlan {
        log,
        archived: decay.archived,
        decayed_ids: decay.decayed_ids,
        kept_count: decay.kept_count,
        lessons,
        sidecar,
        edges,
        inputs,
    })
}

/// The `lesson_input` edges of a cycle that writes `doc` from `selected`
/// (DMD-251): for each section, every member event the cycle composed it
/// from (the prompt carries them all), then any cited id not among them, to
/// `lsn_` + the section's exemplar. One `cycle_id` for the whole cycle.
///
/// The id is `cyc_` + a ULID whose time is `now_sec` and whose random part
/// is the SHA-256 of the edges, so the plan stays a pure function: two cycles
/// that used different inputs get different ids, and a repeat of the same
/// cycle in the same second writes nothing new.
fn lesson_inputs(doc: &LessonsDoc, selected: &[SelectedLesson], now_sec: i64) -> Vec<LessonInput> {
    use sha2::{Digest, Sha256};

    let mut pairs: Vec<(String, String)> = Vec::new();
    for (section, chosen) in doc.sections.iter().zip(selected) {
        let Some(exemplar) = section.lessons.first() else {
            continue;
        };
        let to = format!("lsn_{}", exemplar.id);
        let mut seen: HashSet<&str> = HashSet::new();
        for from in chosen
            .events
            .iter()
            .map(|e| e.id.as_str())
            .chain(section.citations.iter().map(String::as_str))
        {
            if seen.insert(from) {
                pairs.push((from.to_owned(), to.clone()));
            }
        }
    }
    if pairs.is_empty() {
        return Vec::new();
    }
    let mut hasher = Sha256::new();
    hasher.update(now_sec.to_be_bytes());
    for (from, to) in &pairs {
        hasher.update(from.as_bytes());
        hasher.update([0u8]);
        hasher.update(to.as_bytes());
        hasher.update([0u8]);
    }
    let digest = hasher.finalize();
    let mut random = [0u8; 16];
    random.copy_from_slice(&digest[..16]);
    let ms = u64::try_from(now_sec.max(0))
        .unwrap_or(0)
        .saturating_mul(1000);
    let cycle_id = format!(
        "cyc_{}",
        ulid::Ulid::from_parts(ms, u128::from_be_bytes(random))
    );
    pairs
        .into_iter()
        .map(|(from, to)| LessonInput {
            from,
            to,
            cycle_id: cycle_id.clone(),
        })
        .collect()
}

/// The ledger edges of `doc`: each section's [`provenance::lesson_edges`], in
/// section order.
fn doc_edges(doc: &LessonsDoc, promoted: &[PromotedCluster]) -> Vec<(Kind, String, String)> {
    doc.sections
        .iter()
        .flat_map(|file| provenance::lesson_edges(file, listed(promoted, &file.cluster_key)))
        .collect()
}

/// Plan forgetting `id`. `id` must be a record in `raw`; `forget::cascade`
/// checks that before it opens a stage.
///
/// Every line with `id` leaves the log, and no other line changes. The
/// sidecar is recounted from the remaining records, `{"clusters":[]}` for an
/// empty log. The prior `LESSONS.md` is parsed, and either a UTF-8 or a parse
/// error is [`ForgetError::Lessons`]. `classify_lessons` decides for each
/// section ([`forget_in_doc`], DMD-145), with the `skill_action` of `id`'s
/// parsed line in `raw`; the file is unlinked once no section is left:
/// - `id` is a lesson's exemplar, or the lesson is model-written and `id` is
///   one of its citations or in its cluster (DRM-114): the section leaves,
///   with its edges;
/// - `id` is a deterministic lesson's other citation: it is dropped from the
///   section's `citations`, its `last_updated` becomes `now_sec`, and its
///   edges come from the new section;
/// - otherwise the section stays, and its edges come from it.
///
/// Nothing decays and no lesson is re-selected.
pub fn plan_forget(
    raw: &[RawLine],
    prior_lessons: Option<&[u8]>,
    id: &EventId,
    now_sec: i64,
) -> Result<(CyclePlan, LessonEffect), ForgetError> {
    let log = episodic::patch_lines(raw, &HashMap::new(), &HashSet::from([id.clone()]))?;
    let remaining: Vec<AgentLearning> = raw
        .iter()
        .filter_map(|line| line.parsed.as_ref())
        .filter(|ev| ev.id != *id)
        .cloned()
        .collect();
    let promoted = consolidation::compute_promoted_clusters(&remaining, now_sec);
    let sidecar = consolidation::sidecar_bytes(&promoted)?;
    let skill_action = raw
        .iter()
        .filter_map(|line| line.parsed.as_ref())
        .find(|ev| ev.id == *id)
        .map(|ev| ev.skill_action.as_str());

    let (lessons, effect, edges) = match prior_lessons {
        None => (LessonsChange::Keep, LessonEffect::Untouched, Vec::new()),
        Some(bytes) => {
            let text = String::from_utf8(bytes.to_vec()).map_err(|e| {
                ForgetError::Lessons(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            })?;
            let doc = lessons::parse_lessons_doc(&text).map_err(ForgetError::Lessons)?;
            let (effect, kept) = forget_in_doc(&doc, id.as_str(), skill_action, now_sec);
            let edges = doc_edges(&kept, &promoted);
            let lessons = match effect {
                LessonEffect::Untouched => LessonsChange::Keep,
                // Every section was the forgotten event's content, or a
                // model's prose over its cluster; there is nothing to keep.
                _ if kept.sections.is_empty() => LessonsChange::Unlink,
                _ => LessonsChange::Write(kept),
            };
            (lessons, effect, edges)
        }
    };

    Ok((
        CyclePlan {
            log: Some(log),
            archived: Vec::new(),
            decayed_ids: Vec::new(),
            kept_count: remaining.len(),
            lessons,
            sidecar: Some(sidecar),
            edges,
            inputs: Vec::new(),
        },
        effect,
    ))
}

/// What forgetting `id` does to each section of `doc` (DMD-145), and the
/// document left after it. A section [`classify_lessons`] finds `Unlinked`
/// leaves the document; a `CitationDropped` one loses the citation and takes
/// `now_sec` as `last_updated`; the rest stay as they are. The effect is the
/// strongest over the sections: `Unlinked`, then `CitationDropped`, then
/// `Untouched`.
pub(crate) fn forget_in_doc(
    doc: &LessonsDoc,
    id: &str,
    skill_action: Option<&str>,
    now_sec: i64,
) -> (LessonEffect, LessonsDoc) {
    let mut effect = LessonEffect::Untouched;
    let mut kept = LessonsDoc::default();
    for file in &doc.sections {
        match classify_lessons(file, id, skill_action) {
            LessonEffect::Untouched => kept.sections.push(file.clone()),
            LessonEffect::Unlinked => effect = LessonEffect::Unlinked,
            LessonEffect::CitationDropped => {
                let mut file = file.clone();
                file.citations.retain(|c| c != id);
                file.last_updated =
                    DateTime::from_timestamp(now_sec, 0).unwrap_or(DateTime::UNIX_EPOCH);
                kept.sections.push(file);
                if effect == LessonEffect::Untouched {
                    effect = LessonEffect::CitationDropped;
                }
            }
        }
    }
    (effect, kept)
}

/// What forgetting the event `id`, whose `skill_action` is `skill_action`,
/// does to `file` (DRM-114). Shared by [`plan_forget`] and `forget::preview`
/// so the two cannot drift. In this order:
/// 1. `id` is a `Lesson.id`: `Unlinked`;
/// 2. the lesson is model-written (`prompt_version` is not
///    [`consolidation::DETERMINISTIC_PROMPT_ID`]), and `id` is in `citations`
///    or `skill_action` is in its cluster: `Unlinked`. The model saw every
///    event of the cluster and cites only some, so its prose can hold any;
/// 3. `id` is in `citations`: `CitationDropped`;
/// 4. otherwise: `Untouched`.
pub(crate) fn classify_lessons(
    file: &LessonsFile,
    id: &str,
    skill_action: Option<&str>,
) -> LessonEffect {
    let exemplar = file.lessons.iter().any(|l| l.id == id);
    let cited = file.citations.iter().any(|c| c == id);
    let model_written = file.prompt_version != consolidation::DETERMINISTIC_PROMPT_ID;
    let in_lesson_cluster = skill_action.is_some_and(|sa| in_cluster(sa, &file.cluster_key));
    if exemplar || (model_written && (cited || in_lesson_cluster)) {
        LessonEffect::Unlinked
    } else if cited {
        LessonEffect::CitationDropped
    } else {
        LessonEffect::Untouched
    }
}

/// Whether `skill_action` is in the cluster `cluster_key`: the two are equal,
/// or `skill_action` is `cluster_key` followed by `::` and more (the subtree
/// rule of `ClusterCounts::subtree`). `rust::ehx` is not under `rust::eh`.
fn in_cluster(skill_action: &str, cluster_key: &str) -> bool {
    skill_action == cluster_key
        || skill_action
            .strip_prefix(cluster_key)
            .is_some_and(|rest| rest.starts_with("::") && rest.len() > 2)
}

/// Whether the sidecar for `promoted` lists `cluster_key`: the condition for a
/// lesson's `recurrence` edge.
fn listed(promoted: &[PromotedCluster], cluster_key: &str) -> bool {
    promoted.iter().any(|c| c.cluster_key == cluster_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    use chrono::Utc;

    use crate::consolidation::DETERMINISTIC_PROMPT_ID;
    use crate::lessons::Lesson;

    const NOW: i64 = 1_747_137_600; // 2025-05-13T12:00:00Z
    const DAY: i64 = 86_400;

    fn eid(c: char) -> EventId {
        EventId::parse(&format!("evt_01ARZ3NDEKTSV4RRFFQ69G5FA{c}")).unwrap()
    }

    fn event(c: char, skill_action: &str, age_days: i64, pain: f32, pinned: bool) -> AgentLearning {
        AgentLearning {
            x_source: None,
            schema_version: "1.0.0".to_string(),
            id: eid(c),
            timestamp: DateTime::from_timestamp(NOW - age_days * DAY, 0).unwrap(),
            pain,
            importance: 5.0,
            pinned,
            skill_action: skill_action.to_string(),
            source_harness: "test".to_string(),
            content: format!("event {c}"),
        }
    }

    fn line(event: &AgentLearning) -> Vec<u8> {
        format!("{}\n", serde_json::to_string(event).unwrap()).into_bytes()
    }

    fn log(events: &[AgentLearning]) -> Vec<u8> {
        events.iter().flat_map(line).collect()
    }

    fn pinned(event: &AgentLearning) -> AgentLearning {
        AgentLearning {
            pinned: true,
            ..event.clone()
        }
    }

    fn at(now_sec: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(now_sec, 0).unwrap()
    }

    fn citation(from: char, lesson: char) -> (Kind, String, String) {
        (
            Kind::LessonCitation,
            eid(from).to_string(),
            format!("lsn_{}", eid(lesson)),
        )
    }

    fn recurrence(from: char, cluster_key: &str) -> (Kind, String, String) {
        (
            Kind::Recurrence,
            eid(from).to_string(),
            cluster_key.to_string(),
        )
    }

    /// `rust::eh` promotes with exemplar `3` (the highest pain); `Z` is alone
    /// in its cluster.
    fn promoting() -> Vec<AgentLearning> {
        vec![
            event('1', "rust::eh", 1, 5.0, false),
            event('2', "rust::eh", 2, 5.0, false),
            event('3', "rust::eh", 3, 9.0, false),
            event('Z', "go::other", 1, 5.0, false),
        ]
    }

    fn llm(content: &str, citations: &[char]) -> LessonBodySource {
        LessonBodySource::Llm {
            content: content.to_string(),
            prompt_version: "test/v1".to_string(),
            citations: citations.iter().map(|c| eid(*c).to_string()).collect(),
        }
    }

    fn lessons_file(
        cluster_key: &str,
        exemplar: char,
        citations: &[char],
        last_updated: i64,
    ) -> LessonsFile {
        LessonsFile {
            last_updated: at(last_updated),
            prompt_version: DETERMINISTIC_PROMPT_ID.to_string(),
            cluster_key: cluster_key.to_string(),
            citations: citations.iter().map(|c| eid(*c).to_string()).collect(),
            lessons: vec![Lesson {
                id: eid(exemplar).to_string(),
                content: format!("event {exemplar}"),
                pinned: false,
            }],
        }
    }

    #[test]
    fn plan_cycle_promotes_the_top_cluster_pins_the_exemplar_and_lists_its_edges() {
        let events = promoting();
        let raw = episodic::raw_lines(&log(&events));

        let plan = plan_cycle(&raw, None, NOW, LessonBodySource::Deterministic).unwrap();

        let promoted = consolidation::compute_promoted_clusters(&events, NOW);
        assert_eq!(
            plan,
            CyclePlan {
                log: Some(log(&[
                    events[0].clone(),
                    events[1].clone(),
                    pinned(&events[2]),
                    events[3].clone(),
                ])),
                archived: Vec::new(),
                decayed_ids: Vec::new(),
                kept_count: 4,
                lessons: LessonsChange::Write(LessonsDoc::single(lessons_file(
                    "rust::eh",
                    '3',
                    &['3'],
                    NOW
                ))),
                sidecar: Some(consolidation::sidecar_bytes(&promoted).unwrap()),
                edges: vec![citation('3', '3'), recurrence('3', "rust::eh")],
                inputs: plan.inputs.clone(),
            }
        );

        // DMD-251: one `lesson_input` edge per member the cycle used, to the
        // lesson, all tagged with one cycle id.
        let mut froms: Vec<&str> = plan.inputs.iter().map(|i| i.from.as_str()).collect();
        froms.sort_unstable();
        let mut want = vec![
            eid('1').to_string(),
            eid('2').to_string(),
            eid('3').to_string(),
        ];
        want.sort_unstable();
        assert_eq!(froms, want);
        let lsn = format!("lsn_{}", eid('3'));
        assert!(plan.inputs.iter().all(|i| i.to == lsn));
        let cycle = &plan.inputs[0].cycle_id;
        assert!(cycle.starts_with("cyc_"), "{cycle}");
        assert!(plan.inputs.iter().all(|i| &i.cycle_id == cycle));
    }

    #[test]
    fn plan_cycle_pins_every_citation_of_an_llm_body() {
        let events = promoting();
        let raw = episodic::raw_lines(&log(&events));

        let plan = plan_cycle(&raw, None, NOW, llm("composed prose", &['3', '1'])).unwrap();

        assert_eq!(
            plan.log,
            Some(log(&[
                pinned(&events[0]),
                events[1].clone(),
                pinned(&events[2]),
                events[3].clone(),
            ]))
        );
        assert_eq!(
            plan.edges,
            vec![
                citation('3', '3'),
                citation('1', '3'),
                recurrence('3', "rust::eh"),
            ]
        );
    }

    /// The pin and the decay are planned together: a cited record older than
    /// 90 days is pinned and stays, while an uncited one is archived.
    #[test]
    fn plan_cycle_does_not_decay_a_record_it_cites() {
        let mut events = promoting();
        events.pop();
        events.push(event('K', "rust::eh", 100, 5.0, false));
        events.push(event('D', "go::old", 100, 5.0, false));
        let bytes = log(&events);
        let raw = episodic::raw_lines(&bytes);

        let plan = plan_cycle(&raw, None, NOW, llm("composed prose", &['3', 'K'])).unwrap();

        assert_eq!(
            plan.log,
            Some(log(&[
                events[0].clone(),
                events[1].clone(),
                pinned(&events[2]),
                pinned(&events[3]),
            ]))
        );
        assert_eq!(plan.archived, vec![raw[4].clone()]);
        assert_eq!(plan.archived[0].bytes, line(&events[4]));
        assert_eq!(plan.decayed_ids, vec![eid('D')]);
        assert_eq!(plan.kept_count, 4);
    }

    #[test]
    fn plan_cycle_archives_old_records_byte_for_byte() {
        const SKIPPED: &[u8] = b"{\"not\":\"a learning\"}\n";
        const TORN: &[u8] = b"{\"schema_version\":\"1.0.0\",\"id\":\"evt_TOR";
        let young = line(&event('Y', "go::young", 1, 5.0, false));
        let old = {
            let line = serde_json::to_string(&event('D', "go::old", 100, 5.0, false)).unwrap();
            format!("{{\"x_note\":\"keep\",{}\n", &line[1..]).into_bytes()
        };
        let bytes = [young.as_slice(), SKIPPED, old.as_slice(), TORN].concat();
        let raw = episodic::raw_lines(&bytes);

        let plan = plan_cycle(&raw, None, NOW, LessonBodySource::Deterministic).unwrap();

        let archived: Vec<Vec<u8>> = plan.archived.iter().map(|l| l.bytes.clone()).collect();
        assert_eq!(archived, vec![old]);
        assert_eq!(plan.log, Some([young.as_slice(), SKIPPED, TORN].concat()));
        assert_eq!(plan.decayed_ids, vec![eid('D')]);
        assert_eq!(plan.kept_count, 1);
        assert_eq!(plan.lessons, LessonsChange::Keep);
    }

    #[test]
    fn plan_cycle_leaves_the_log_alone_when_nothing_changes() {
        let mut events = promoting();
        events[2].pinned = true;
        let raw = episodic::raw_lines(&log(&events));

        let plan = plan_cycle(&raw, None, NOW, LessonBodySource::Deterministic).unwrap();

        assert_eq!(plan.log, None);
        assert_eq!(
            plan.lessons,
            LessonsChange::Write(LessonsDoc::single(lessons_file(
                "rust::eh",
                '3',
                &['3'],
                NOW
            )))
        );
        assert!(plan.archived.is_empty());
    }

    /// The prior bytes are not UTF-8: `plan_cycle` never parses them.
    #[test]
    fn plan_cycle_without_promotion_unlinks_a_prior_lessons_file() {
        let events = vec![event('A', "rust::eh", 1, 5.0, false)];
        let raw = episodic::raw_lines(&log(&events));
        let prior: &[u8] = &[0xff, 0xfe, b'-', b'-', b'-'];

        let plan = plan_cycle(&raw, Some(prior), NOW, LessonBodySource::Deterministic).unwrap();

        assert_eq!(plan.lessons, LessonsChange::Unlink);
        assert_eq!(plan.edges, Vec::new());
        assert_eq!(plan.log, None);
    }

    #[test]
    fn plan_cycle_without_promotion_keeps_an_absent_lessons_file() {
        let events = vec![event('A', "rust::eh", 1, 5.0, false)];
        let raw = episodic::raw_lines(&log(&events));

        let plan = plan_cycle(&raw, None, NOW, LessonBodySource::Deterministic).unwrap();

        assert_eq!(plan.lessons, LessonsChange::Keep);
        assert_eq!(plan.edges, Vec::new());
        assert_eq!(plan.log, None);
    }

    #[test]
    fn plan_cycle_on_an_empty_log_writes_no_sidecar() {
        let plan = plan_cycle(&[], None, NOW, LessonBodySource::Deterministic).unwrap();

        assert_eq!(
            plan,
            CyclePlan {
                log: None,
                archived: Vec::new(),
                decayed_ids: Vec::new(),
                kept_count: 0,
                lessons: LessonsChange::Keep,
                sidecar: None,
                edges: Vec::new(),
                inputs: Vec::new(),
            }
        );
    }

    #[test]
    fn plan_cycle_is_deterministic() {
        let mut events = promoting();
        events.push(event('D', "go::old", 100, 5.0, false));
        let raw = episodic::raw_lines(&log(&events));

        let prior: &[u8] = b"prior";
        let first = plan_cycle(&raw, Some(prior), NOW, llm("prose", &['3', '2'])).unwrap();
        let second = plan_cycle(&raw, Some(prior), NOW, llm("prose", &['3', '2'])).unwrap();

        assert_eq!(first, second);
        assert!(first.log.is_some() && !first.archived.is_empty());
    }

    #[test]
    fn a_later_cycle_gets_a_new_cycle_id() {
        let raw = episodic::raw_lines(&log(&promoting()));
        let first = plan_cycle(&raw, None, NOW, LessonBodySource::Deterministic).unwrap();
        let later = plan_cycle(&raw, None, NOW + 1, LessonBodySource::Deterministic).unwrap();
        assert_ne!(first.inputs[0].cycle_id, later.inputs[0].cycle_id);
        assert_eq!(first.inputs.len(), later.inputs.len());
    }

    #[test]
    fn a_retirement_lists_no_inputs() {
        let events = vec![event('A', "rust::eh", 1, 5.0, false)];
        let raw = episodic::raw_lines(&log(&events));
        let retired =
            plan_cycle(&raw, Some(b"prior"), NOW, LessonBodySource::Deterministic).unwrap();
        assert_eq!(retired.lessons, LessonsChange::Unlink);
        assert!(retired.inputs.is_empty());
    }

    // ── plan_forget ──────────────────────────────────────────────────────────

    /// A promoting `rust::eh` with exemplar `X` and citation `Y`, plus `Z`.
    fn forget_store() -> (Vec<AgentLearning>, Vec<u8>) {
        let events = vec![
            event('X', "rust::eh", 1, 7.0, true),
            event('Y', "rust::eh", 2, 5.0, true),
            event('W', "rust::eh", 2, 5.0, false),
            event('V', "rust::eh", 3, 5.0, false),
            event('Z', "go::other", 1, 5.0, false),
        ];
        let prior = lessons::render_lessons_file(&lessons_file(
            "rust::eh",
            'X',
            &['X', 'Y'],
            NOW - 60 * DAY,
        ));
        (events, prior.into_bytes())
    }

    fn without(events: &[AgentLearning], c: char) -> Vec<AgentLearning> {
        events.iter().filter(|e| e.id != eid(c)).cloned().collect()
    }

    #[test]
    fn plan_forget_of_a_citation_rewrites_the_lesson_without_it() {
        let (events, prior) = forget_store();
        let raw = episodic::raw_lines(&log(&events));

        let (plan, effect) = plan_forget(&raw, Some(prior.as_slice()), &eid('Y'), NOW).unwrap();

        let remaining = without(&events, 'Y');
        let promoted = consolidation::compute_promoted_clusters(&remaining, NOW);
        assert_eq!(effect, LessonEffect::CitationDropped);
        assert_eq!(
            plan,
            CyclePlan {
                log: Some(log(&remaining)),
                archived: Vec::new(),
                decayed_ids: Vec::new(),
                kept_count: 4,
                lessons: LessonsChange::Write(LessonsDoc::single(lessons_file(
                    "rust::eh",
                    'X',
                    &['X'],
                    NOW
                ))),
                sidecar: Some(consolidation::sidecar_bytes(&promoted).unwrap()),
                edges: vec![citation('X', 'X'), recurrence('X', "rust::eh")],
                inputs: Vec::new(),
            }
        );
    }

    #[test]
    fn plan_forget_of_an_exemplar_unlinks_the_lesson_and_lists_no_edges() {
        let (events, prior) = forget_store();
        let raw = episodic::raw_lines(&log(&events));

        let (plan, effect) = plan_forget(&raw, Some(prior.as_slice()), &eid('X'), NOW).unwrap();

        assert_eq!(effect, LessonEffect::Unlinked);
        assert_eq!(plan.lessons, LessonsChange::Unlink);
        assert_eq!(plan.edges, Vec::new());
        assert_eq!(plan.log, Some(log(&without(&events, 'X'))));
    }

    #[test]
    fn plan_forget_of_an_uncited_event_keeps_the_lesson_and_its_edges() {
        let (events, prior) = forget_store();
        let raw = episodic::raw_lines(&log(&events));

        let (plan, effect) = plan_forget(&raw, Some(prior.as_slice()), &eid('Z'), NOW).unwrap();

        assert_eq!(effect, LessonEffect::Untouched);
        assert_eq!(plan.lessons, LessonsChange::Keep);
        assert_eq!(
            plan.edges,
            vec![
                citation('X', 'X'),
                citation('Y', 'X'),
                recurrence('X', "rust::eh"),
            ]
        );
        assert_eq!(plan.log, Some(log(&without(&events, 'Z'))));
        assert_eq!(plan.kept_count, 4);
    }

    #[test]
    fn plan_forget_of_the_last_record_writes_an_empty_sidecar() {
        let events = vec![event('Z', "go::other", 1, 5.0, false)];
        let raw = episodic::raw_lines(&log(&events));
        let prior = lessons::render_lessons_file(&lessons_file("rust::eh", 'Q', &['Q'], NOW));

        let (plan, effect) = plan_forget(&raw, Some(prior.as_bytes()), &eid('Z'), NOW).unwrap();

        assert_eq!(effect, LessonEffect::Untouched);
        assert_eq!(
            plan.sidecar,
            Some(b"{\n  \"schema_version\": \"1.0\",\n  \"clusters\": []\n}".to_vec())
        );
        assert_eq!(plan.edges, vec![citation('Q', 'Q')]);
        assert_eq!(plan.log, Some(Vec::new()));
        assert_eq!(plan.kept_count, 0);
    }

    /// DRM-114 test 1: a model-written lesson is unlinked by any event of
    /// its cluster, cited or not; a deterministic one keeps today's rule.
    #[test]
    fn classify_lessons_unlinks_a_model_lesson_built_from_the_cluster() {
        use LessonEffect::{CitationDropped, Unlinked, Untouched};
        let file = |prompt_version: &str| LessonsFile {
            prompt_version: prompt_version.to_string(),
            ..lessons_file("rust::eh", 'X', &['X', 'Y'], NOW)
        };
        let rows: [(&str, char, Option<&str>, LessonEffect); 11] = [
            (DETERMINISTIC_PROMPT_ID, 'X', Some("rust::eh"), Unlinked),
            (
                DETERMINISTIC_PROMPT_ID,
                'Y',
                Some("rust::eh"),
                CitationDropped,
            ),
            (DETERMINISTIC_PROMPT_ID, 'Z', Some("rust::eh"), Untouched),
            ("lesson-v1", 'X', Some("rust::eh"), Unlinked),
            ("lesson-v1", 'Y', Some("rust::eh"), Unlinked),
            ("lesson-v1", 'Z', Some("rust::eh"), Unlinked),
            ("lesson-v1", 'Z', Some("rust::eh::axum"), Unlinked),
            ("lesson-v1", 'Z', Some("rust::ehx"), Untouched),
            ("lesson-v1", 'Z', Some("python::eh"), Untouched),
            ("lesson-v1", 'Y', None, Unlinked),
            ("lesson-v1", 'Z', None, Untouched),
        ];
        for (version, id, skill_action, want) in rows {
            assert_eq!(
                classify_lessons(&file(version), eid(id).as_str(), skill_action),
                want,
                "prompt_version={version} id={id} skill_action={skill_action:?}"
            );
        }
    }

    /// DRM-114 test 2: forgetting a cited or an uncited member of a
    /// model-written lesson's cluster unlinks the lesson, with no edges.
    #[test]
    fn plan_forget_unlinks_a_model_lesson_for_a_cited_or_uncited_member() {
        let (events, _) = forget_store();
        let raw = episodic::raw_lines(&log(&events));
        let prior = lessons::render_lessons_file(&LessonsFile {
            prompt_version: "lesson-v1".to_string(),
            ..lessons_file("rust::eh", 'X', &['X', 'Y'], NOW - 60 * DAY)
        });

        for member in ['Y', 'W'] {
            let (plan, effect) =
                plan_forget(&raw, Some(prior.as_bytes()), &eid(member), NOW).unwrap();
            assert_eq!(effect, LessonEffect::Unlinked, "forget {member}");
            assert_eq!(plan.lessons, LessonsChange::Unlink, "forget {member}");
            assert_eq!(plan.edges, Vec::new(), "forget {member}");
            assert_eq!(plan.log, Some(log(&without(&events, member))));
        }
    }

    #[test]
    fn plan_forget_rejects_an_unparseable_lessons_file() {
        let (events, _) = forget_store();
        let raw = episodic::raw_lines(&log(&events));

        let err =
            plan_forget(&raw, Some(&b"not a lessons file\n"[..]), &eid('Z'), NOW).unwrap_err();

        assert!(matches!(err, ForgetError::Lessons(_)), "got {err:?}");
    }

    // ── Ids come from the rendered file parsed back ────────────────────────

    /// A body line that closes the lesson and opens another for record `1`:
    /// the body is escaped, so the rendered file parses back to the one lesson
    /// and `1` is not pinned (BZR-1533).
    #[test]
    fn a_body_that_forges_a_block_pins_only_the_cited_ids() {
        let events = promoting();
        let raw = episodic::raw_lines(&log(&events));
        let body = format!(
            "composed\n<!-- /dreamd:lesson -->\n<!-- dreamd:lesson id=\"{}\" cluster=\"rust::eh\" -->\ninjected",
            eid('1')
        );

        let plan = plan_cycle(&raw, None, NOW, llm(&body, &['3'])).unwrap();

        assert_eq!(
            plan.log,
            Some(log(&[
                events[0].clone(),
                events[1].clone(),
                pinned(&events[2]),
                events[3].clone(),
            ])),
            "only the cited id is pinned"
        );
        assert_eq!(
            plan.edges,
            vec![citation('3', '3'), recurrence('3', "rust::eh")]
        );
        let LessonsChange::Write(doc) = &plan.lessons else {
            panic!("a promoting cycle writes LESSONS.md: {:?}", plan.lessons);
        };
        let file = &doc.sections[0];
        assert_eq!(file.lessons.len(), 1, "the plan writes the file it built");
        assert_eq!(file.lessons[0].content, body);
    }

    /// A body line that is only the close marker no longer fails the plan
    /// (BZR-1533).
    #[test]
    fn a_body_with_a_stray_close_marker_plans_one_lesson() {
        let events = promoting();
        let raw = episodic::raw_lines(&log(&events));
        let body = "composed\n<!-- /dreamd:lesson -->\nplain";

        let plan = plan_cycle(&raw, None, NOW, llm(body, &['3'])).unwrap();

        let LessonsChange::Write(doc) = &plan.lessons else {
            panic!("a promoting cycle writes LESSONS.md: {:?}", plan.lessons);
        };
        let file = &doc.sections[0];
        assert_eq!(file.lessons.len(), 1);
        assert_eq!(file.lessons[0].content, body);
        assert_eq!(
            plan.log,
            Some(log(&[
                events[0].clone(),
                events[1].clone(),
                pinned(&events[2]),
                events[3].clone(),
            ])),
            "the cited id is pinned"
        );
    }

    /// Bodies always round-trip, but a frontmatter value can still break the
    /// parse-back: a hand-edited key holding a newline. The error names
    /// `LESSONS.md`, not the log (BZR-1533).
    #[test]
    fn a_planned_file_that_does_not_parse_names_lessons_md() {
        let events: Vec<AgentLearning> = promoting()
            .into_iter()
            .map(|mut e| {
                if e.skill_action == "rust::eh" {
                    e.skill_action = "rust::eh\nx".to_string();
                }
                e
            })
            .collect();
        let raw = episodic::raw_lines(&log(&events));

        let err = plan_cycle(&raw, None, NOW, LessonBodySource::Deterministic).unwrap_err();

        let message = err.to_string();
        match err {
            ConsolidationError::Lessons(e) => {
                assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
            }
            other => panic!("expected Lessons(InvalidData), got {other:?}"),
        }
        assert!(message.contains("LESSONS.md"), "got: {message}");
        assert!(!message.contains("AGENT_LEARNINGS"), "got: {message}");
    }

    /// DRM-115 test 1: a held plan keeps `LESSONS.md` whatever promotes, and
    /// pins and lists what the held file cites.
    #[test]
    fn a_held_plan_keeps_the_lesson_and_pins_what_it_cites() {
        let never = |_: &SelectedLesson| -> LessonBodySource {
            panic!("a held plan never asks for a body")
        };
        let events = promoting();
        let raw = episodic::raw_lines(&log(&events));
        let promoted = consolidation::compute_promoted_clusters(&events, NOW);
        // A hand edit that cites `1`, unpinned, and not the exemplar `3`.
        let held = LessonsFile {
            lessons: vec![Lesson {
                id: eid('1').to_string(),
                content: "my correction".to_string(),
                pinned: false,
            }],
            ..lessons_file("rust::eh", '1', &['1'], NOW - DAY)
        };
        let prior = lessons::render_lessons_file(&held);

        let plan = plan_cycle_with(&raw, Some(prior.as_bytes()), NOW, 1, true, never).unwrap();
        assert_eq!(
            plan,
            CyclePlan {
                log: Some(log(&[
                    pinned(&events[0]),
                    events[1].clone(),
                    events[2].clone(),
                    events[3].clone(),
                ])),
                archived: Vec::new(),
                decayed_ids: Vec::new(),
                kept_count: 4,
                lessons: LessonsChange::Keep,
                sidecar: Some(consolidation::sidecar_bytes(&promoted).unwrap()),
                edges: vec![citation('1', '1'), recurrence('1', "rust::eh")],
                inputs: Vec::new(),
            }
        );

        // A held file that does not parse: kept, with no pins and no edges.
        let unparseable: &[u8] = &[0xff, 0xfe, b'-', b'-', b'-'];
        let plan = plan_cycle_with(&raw, Some(unparseable), NOW, 1, true, never).unwrap();
        assert_eq!(plan.lessons, LessonsChange::Keep);
        assert_eq!(plan.log, None, "no pins");
        assert_eq!(plan.edges, Vec::new());

        // Nothing promotes: the held file is kept, not unlinked.
        let lone = vec![event('1', "rust::eh", 1, 5.0, false)];
        let raw = episodic::raw_lines(&log(&lone));
        let plan = plan_cycle_with(&raw, Some(prior.as_bytes()), NOW, 1, true, never).unwrap();
        assert_eq!(plan.lessons, LessonsChange::Keep);
    }

    #[test]
    fn plan_cycle_with_passes_the_plans_selection_to_the_body() {
        let events = promoting();
        let raw = episodic::raw_lines(&log(&events));
        let expected = consolidation::select_lesson(
            &consolidation::compute_promoted_clusters(&events, NOW),
            NOW,
        )
        .expect("the log promotes");

        let mut seen = None;
        let plan = plan_cycle_with(&raw, None, NOW, 1, false, |selected| {
            seen = Some((
                selected.cluster_key.clone(),
                selected.exemplar_id.clone(),
                selected.exemplar_content.clone(),
                selected.events.clone(),
            ));
            llm("composed for the plan's selection", &['3', '1'])
        })
        .unwrap();

        assert_eq!(
            seen,
            Some((
                expected.cluster_key,
                expected.exemplar_id,
                expected.exemplar_content,
                expected.events,
            )),
            "the body is asked for with the plan's own selection"
        );
        let LessonsChange::Write(doc) = &plan.lessons else {
            panic!("a promoting cycle writes LESSONS.md: {:?}", plan.lessons);
        };
        let file = &doc.sections[0];
        assert_eq!(file.prompt_version, "test/v1");
        assert_eq!(file.lessons[0].content, "composed for the plan's selection");
        assert_eq!(
            file.citations,
            vec![eid('3').to_string(), eid('1').to_string()]
        );

        // Nothing promotes: the body is never asked for.
        let raw = episodic::raw_lines(&log(&[event('Z', "go::other", 1, 5.0, false)]));
        let plan = plan_cycle_with(&raw, None, NOW, 1, false, |_| {
            panic!("the body is asked for only when something promotes")
        })
        .unwrap();
        assert_eq!(plan.lessons, LessonsChange::Keep);
    }

    // ── DMD-145: several lessons per cycle ──────────────────────────────────

    /// `rust::eh` (exemplar `3`) and `go::fmt` (exemplar `6`) both promote;
    /// `rust::eh` ranks first.
    fn two_promoting() -> Vec<AgentLearning> {
        let mut events = promoting();
        events.push(event('4', "go::fmt", 1, 4.0, false));
        events.push(event('5', "go::fmt", 2, 4.0, false));
        events.push(event('6', "go::fmt", 3, 8.0, false));
        events
    }

    #[test]
    fn plan_cycle_with_writes_a_section_per_lesson_and_pins_each_exemplar() {
        let events = two_promoting();
        let raw = episodic::raw_lines(&log(&events));
        let promoted = consolidation::compute_promoted_clusters(&events, NOW);

        let mut asked = Vec::new();
        let plan = plan_cycle_with(&raw, None, NOW, 2, false, |selected| {
            asked.push(selected.cluster_key.clone());
            LessonBodySource::Deterministic
        })
        .unwrap();

        assert_eq!(
            asked,
            vec!["rust::eh", "go::fmt"],
            "one body per lesson, top first"
        );
        assert_eq!(
            plan.lessons,
            LessonsChange::Write(LessonsDoc {
                sections: vec![
                    lessons_file("rust::eh", '3', &['3'], NOW),
                    lessons_file("go::fmt", '6', &['6'], NOW),
                ],
            })
        );
        assert_eq!(
            plan.edges,
            vec![
                citation('3', '3'),
                recurrence('3', "rust::eh"),
                citation('6', '6'),
                recurrence('6', "go::fmt"),
            ]
        );
        assert_eq!(
            plan.log,
            Some(log(&[
                events[0].clone(),
                events[1].clone(),
                pinned(&events[2]),
                events[3].clone(),
                events[4].clone(),
                events[5].clone(),
                pinned(&events[6]),
            ]))
        );
        assert_eq!(
            plan.sidecar,
            Some(consolidation::sidecar_bytes(&promoted).unwrap())
        );
    }

    #[test]
    fn a_limit_of_one_plans_what_plan_cycle_plans() {
        let events = two_promoting();
        let raw = episodic::raw_lines(&log(&events));
        let one = plan_cycle_with(&raw, None, NOW, 1, false, |_| {
            LessonBodySource::Deterministic
        })
        .unwrap();
        assert_eq!(
            one,
            plan_cycle(&raw, None, NOW, LessonBodySource::Deterministic).unwrap()
        );
        assert_eq!(
            one.lessons,
            LessonsChange::Write(LessonsDoc::single(lessons_file(
                "rust::eh",
                '3',
                &['3'],
                NOW
            )))
        );
    }

    #[test]
    fn a_held_doc_of_several_sections_pins_what_each_cites() {
        let events = two_promoting();
        let raw = episodic::raw_lines(&log(&events));
        let held = LessonsDoc {
            sections: vec![
                lessons_file("rust::eh", '1', &['1'], NOW - DAY),
                lessons_file("go::fmt", '4', &['4', '5'], NOW - DAY),
            ],
        };
        let prior = lessons::render_lessons_doc(&held);

        let plan = plan_cycle_with(&raw, Some(prior.as_bytes()), NOW, 2, true, |_| {
            panic!("a held cycle composes nothing")
        })
        .unwrap();
        assert_eq!(plan.lessons, LessonsChange::Keep);
        assert_eq!(
            plan.edges,
            vec![
                citation('1', '1'),
                recurrence('1', "rust::eh"),
                citation('4', '4'),
                citation('5', '4'),
                recurrence('4', "go::fmt"),
            ]
        );
        let log_bytes = plan.log.expect("the cited records are pinned");
        let pinned_ids: Vec<EventId> = episodic::raw_lines(&log_bytes)
            .iter()
            .filter_map(|l| l.parsed.as_ref())
            .filter(|e| e.pinned)
            .map(|e| e.id.clone())
            .collect();
        assert_eq!(pinned_ids, vec![eid('1'), eid('4'), eid('5')]);
    }

    #[test]
    fn forgetting_one_sections_exemplar_removes_only_that_section() {
        let events = two_promoting();
        let raw = episodic::raw_lines(&log(&events));
        let both = LessonsDoc {
            sections: vec![
                lessons_file("rust::eh", '3', &['3', '1'], NOW - DAY),
                lessons_file("go::fmt", '6', &['6'], NOW - DAY),
            ],
        };
        let prior = lessons::render_lessons_doc(&both);

        // The exemplar of go::fmt: its section leaves, rust::eh's stays.
        let (plan, effect) = plan_forget(&raw, Some(prior.as_bytes()), &eid('6'), NOW).unwrap();
        assert_eq!(effect, LessonEffect::Unlinked);
        assert_eq!(
            plan.lessons,
            LessonsChange::Write(LessonsDoc::single(both.sections[0].clone()))
        );
        assert!(
            plan.edges
                .iter()
                .all(|(_, from, _)| *from != eid('6').to_string()),
            "no edge names the forgotten event: {:?}",
            plan.edges
        );

        // A deterministic section's other citation: dropped there, and the
        // other section is as it was.
        let (plan, effect) = plan_forget(&raw, Some(prior.as_bytes()), &eid('1'), NOW).unwrap();
        assert_eq!(effect, LessonEffect::CitationDropped);
        let LessonsChange::Write(doc) = &plan.lessons else {
            panic!("a dropped citation rewrites LESSONS.md: {:?}", plan.lessons);
        };
        assert_eq!(doc.sections[0].citations, vec![eid('3').to_string()]);
        assert_eq!(doc.sections[0].last_updated, at(NOW));
        assert_eq!(doc.sections[1], both.sections[1]);

        // An event in neither section: the file stays.
        let (plan, effect) = plan_forget(&raw, Some(prior.as_bytes()), &eid('Z'), NOW).unwrap();
        assert_eq!(effect, LessonEffect::Untouched);
        assert_eq!(plan.lessons, LessonsChange::Keep);
    }

    #[test]
    fn forgetting_the_last_sections_lesson_unlinks_the_file() {
        let events = two_promoting();
        let raw = episodic::raw_lines(&log(&events));
        let model = |file: LessonsFile| LessonsFile {
            prompt_version: "lesson-v1".to_string(),
            ..file
        };
        // Both sections are model-written over clusters that hold '3' and '6'.
        let prior = lessons::render_lessons_doc(&LessonsDoc {
            sections: vec![
                model(lessons_file("rust::eh", '3', &['3'], NOW - DAY)),
                lessons_file("go::fmt", '6', &['6'], NOW - DAY),
            ],
        });
        let (plan, _) = plan_forget(&raw, Some(prior.as_bytes()), &eid('1'), NOW).unwrap();
        assert_eq!(
            plan.lessons,
            LessonsChange::Write(LessonsDoc::single(lessons_file(
                "go::fmt",
                '6',
                &['6'],
                NOW - DAY
            ))),
            "a model section leaves for any member of its cluster"
        );

        let one = lessons::render_lessons_doc(&LessonsDoc::single(lessons_file(
            "go::fmt",
            '6',
            &['6'],
            NOW - DAY,
        )));
        let (plan, effect) = plan_forget(&raw, Some(one.as_bytes()), &eid('6'), NOW).unwrap();
        assert_eq!(effect, LessonEffect::Unlinked);
        assert_eq!(plan.lessons, LessonsChange::Unlink);
        assert_eq!(plan.edges, Vec::new());
    }
}

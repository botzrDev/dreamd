//! Index coverage by set difference (BZR-1236).
//!
//! The episodic log is the source of truth, and the index is a cache of it.
//! This module compares the two as sets of event ids: the log's records on one
//! side, the alive `evt_` terms of the `event_id` field on the other, both
//! keyed by the 26-byte ULID body.
//!
//! `cover` closes the difference on a writer: it adds log ids the index does
//! not hold, re-adds ids with more than one alive document, and deletes indexed
//! ids the log does not hold. `TantivyIndexHandle::open` runs it at every open,
//! and the indexer task runs it on `IndexerMsg::Resync`. Neither a watermark nor
//! the order ids arrived in enters into it, so a gap below the watermark and a
//! lost watermark both heal.
//!
//! [`assess_index_coverage`] reports the same difference from the committed
//! index with no writer and no lock. [`assess_index`] adds the content check
//! for `dreamd doctor` (DRM-118): a log record whose indexed fields differ from
//! its one alive document. `cover` does not heal that; `dreamd doctor
//! --repair` does.

use std::collections::{BTreeSet, HashMap};

use dreamd_protocol::AgentLearning;
use tantivy::schema::{Field, IndexRecordOption, Value};
use tantivy::{
    DocSet, Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument, Term, TERMINATED,
};

use crate::index::{
    SchemaFields, CONTENT_FIELD, EVENT_ID_FIELD, IMPORTANCE_FIELD, PAIN_FIELD, SKILL_ACTION_FIELD,
    TIMESTAMP_SEC_FIELD,
};
use crate::layout::AgentRoot;
use crate::server::index_freshness::read_jsonl_events;
use crate::server::index_map::{tantivy_to_index, IndexError};
use crate::server::indexer_actor::add_document;
use crate::server::tantivy_handle::INDEX_DIR_NAME;

/// A pass skips its deletes when they would remove more than half of the
/// indexed ids and at least this many.
const MASS_DELETE_FLOOR: usize = 64;

/// The 26-byte ULID body of an `evt_` id. Both sides of the difference use it.
pub(crate) type IdKey = [u8; 26];

/// The index side of the difference: what one scan of the `event_id` terms
/// found.
#[derive(Debug, Default)]
pub(crate) struct Indexed {
    /// Alive episodic docs per id.
    pub(crate) alive: HashMap<IdKey, u32>,
    /// `evt_` terms whose body is not 26 bytes, by their full bytes.
    pub(crate) malformed: BTreeSet<Vec<u8>>,
}

pub(crate) fn scan_indexed(reader: &IndexReader, event_id: Field) -> tantivy::Result<Indexed> {
    let searcher = reader.searcher();
    let mut out = Indexed::default();
    for segment in searcher.segment_readers() {
        let inverted = segment.inverted_index(event_id)?;
        let alive = segment.alive_bitset();
        let mut terms = inverted
            .terms()
            .range()
            .ge(b"evt_")
            .lt(b"evt`")
            .into_stream()?;
        while terms.advance() {
            let mut postings =
                inverted.read_postings_from_terminfo(terms.value(), IndexRecordOption::Basic)?;
            let mut n = 0u32;
            let mut doc = postings.doc();
            while doc != TERMINATED {
                if alive.is_none_or(|bits| bits.is_alive(doc)) {
                    n += 1;
                }
                doc = postings.advance();
            }
            if n == 0 {
                continue;
            }
            match <IdKey>::try_from(&terms.key()[4..]) {
                Ok(key) => *out.alive.entry(key).or_insert(0) += n,
                Err(_) => {
                    out.malformed.insert(terms.key().to_vec());
                }
            }
        }
    }
    Ok(out)
}

/// The set difference between the log and the index.
#[derive(Debug, Default)]
pub(crate) struct Diff<'a> {
    /// Log records with no alive document, in log order.
    pub(crate) missing: Vec<&'a AgentLearning>,
    /// Log records with more than one alive document, in log order.
    pub(crate) duplicated: Vec<&'a AgentLearning>,
    /// Indexed keys with no log record, sorted.
    pub(crate) not_in_log: Vec<IdKey>,
    /// `evt_` terms whose body is not 26 bytes, sorted.
    pub(crate) malformed: Vec<Vec<u8>>,
}

/// The key of a log record. `EventId` guarantees `evt_` plus 26 characters.
fn key_of(event: &AgentLearning) -> IdKey {
    <IdKey>::try_from(&event.id.as_str().as_bytes()[4..])
        .expect("EventId is evt_ followed by 26 characters")
}

/// The one difference rule; [`cover`] and [`assess_index_coverage`] share it.
///
/// When the log repeats an id, the last record wins. `check_store` reports the
/// repeat itself as `DuplicateEventId`.
pub(crate) fn diff<'a>(log: &'a [AgentLearning], indexed: &Indexed) -> Diff<'a> {
    let mut last: HashMap<IdKey, usize> = HashMap::with_capacity(log.len());
    for (i, event) in log.iter().enumerate() {
        last.insert(key_of(event), i);
    }
    let mut out = Diff::default();
    for (i, event) in log.iter().enumerate() {
        let key = key_of(event);
        if last[&key] != i {
            continue;
        }
        match indexed.alive.get(&key).copied().unwrap_or(0) {
            0 => out.missing.push(event),
            1 => {}
            _ => out.duplicated.push(event),
        }
    }
    out.not_in_log = indexed
        .alive
        .keys()
        .filter(|key| !last.contains_key(*key))
        .copied()
        .collect();
    out.not_in_log.sort_unstable();
    out.malformed = indexed.malformed.iter().cloned().collect();
    out
}

/// What one coverage pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CoverageReport {
    /// Log ids that had no alive document and were added.
    pub added: usize,
    /// Log ids that had more than one alive document and were re-added once.
    pub healed: usize,
    /// Indexed terms with no log record that were deleted.
    pub deleted: usize,
    /// Indexed terms with no log record that the mass-delete guard kept.
    pub deletes_skipped: usize,
}

/// Close the difference between `events` and the index on `writer`.
///
/// `reader` must be a Manual-reload reader over the writer's index; it is
/// reloaded here, so it sees the last commit and nothing after it.
///
/// Deletes are skipped, with one `warn!`, when the log has no records, or when
/// they would remove more than half of the indexed ids and at least
/// [`MASS_DELETE_FLOOR`]. Adds and heals still run. Does not commit: the
/// caller owns the commit.
pub(crate) fn cover(
    writer: &mut IndexWriter<TantivyDocument>,
    fields: &SchemaFields,
    reader: &IndexReader,
    events: &[AgentLearning],
) -> Result<CoverageReport, IndexError> {
    reader.reload().map_err(tantivy_to_index)?;
    let indexed = scan_indexed(reader, fields.event_id).map_err(tantivy_to_index)?;
    let diff = diff(events, &indexed);

    let mut report = CoverageReport::default();
    for event in &diff.missing {
        add_document(writer, fields, event)?;
        report.added += 1;
    }
    for event in &diff.duplicated {
        add_document(writer, fields, event)?;
        report.healed += 1;
    }

    let deletes = diff.not_in_log.len() + diff.malformed.len();
    let indexed_ids = indexed.alive.len() + indexed.malformed.len();
    if deletes > 0 {
        let mass = deletes * 2 > indexed_ids && deletes >= MASS_DELETE_FLOOR;
        if events.is_empty() || mass {
            report.deletes_skipped = deletes;
            tracing::warn!(
                log_records = events.len(),
                indexed = indexed_ids,
                not_in_log = deletes,
                "the index holds ids the episodic log does not; kept them, because \
                 the log is empty or they are most of the index. Run \
                 `dreamd doctor --repair` to rebuild the index from the log"
            );
        } else {
            for key in &diff.not_in_log {
                let term = [b"evt_".as_slice(), key.as_slice()].concat();
                delete_event_id_term(writer, fields.event_id, &term);
            }
            for term in &diff.malformed {
                delete_event_id_term(writer, fields.event_id, term);
            }
            report.deleted = deletes;
        }
    }

    if report != CoverageReport::default() {
        tracing::info!(
            added = report.added,
            healed = report.healed,
            deleted = report.deleted,
            deletes_skipped = report.deletes_skipped,
            "index coverage pass"
        );
    }
    Ok(report)
}

/// Delete every document whose `event_id` term is `bytes`. A text field's
/// terms are UTF-8, so a term the scan read back always converts.
fn delete_event_id_term(writer: &mut IndexWriter<TantivyDocument>, field: Field, bytes: &[u8]) {
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            writer.delete_term(Term::from_field_text(field, text));
        }
        Err(e) => tracing::warn!(error = %e, "event_id term is not UTF-8; not deleted"),
    }
}

/// The set difference between the log and the committed index, as counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndexCoverage {
    /// `false` when there is no committed index (`index/meta.json` absent).
    pub present: bool,
    /// Log records with no alive document.
    pub missing: usize,
    /// Indexed `evt_` terms with no log record, malformed terms included.
    pub not_in_log: usize,
    /// Log records with more than one alive document.
    pub duplicated: usize,
}

/// Log records whose indexed fields differ from their one alive document (DRM-118).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContentDrift {
    /// How many such records.
    pub changed: usize,
    /// The first three of their ids, in log order.
    pub first_ids: Vec<String>,
}

/// The committed index compared with the log: the id-set difference and the content check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexAssessment {
    /// The id-set difference, as [`assess_index_coverage`] reports it.
    pub coverage: IndexCoverage,
    /// The content check.
    pub content: ContentDrift,
}

/// How many ids [`ContentDrift::first_ids`] keeps.
const FIRST_IDS: usize = 3;

/// One read of the committed index and the log: what both assessments start
/// from.
struct Committed {
    reader: IndexReader,
    indexed: Indexed,
    events: Vec<AgentLearning>,
}

/// Open the committed index read-only, scan its `evt_` terms and read the log.
/// `None` when there is no committed index (`index/meta.json` absent).
fn read_committed(agent_root: &AgentRoot) -> Result<Option<Committed>, IndexError> {
    let index_dir = agent_root.dreamd_dir().join(INDEX_DIR_NAME);
    if !index_dir.join("meta.json").exists() {
        return Ok(None);
    }
    let index = Index::open_in_dir(&index_dir).map_err(tantivy_to_index)?;
    let event_id = index
        .schema()
        .get_field(EVENT_ID_FIELD)
        .map_err(tantivy_to_index)?;
    let reader: IndexReader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()
        .map_err(tantivy_to_index)?;
    reader.reload().map_err(tantivy_to_index)?;
    let indexed = scan_indexed(&reader, event_id).map_err(tantivy_to_index)?;
    let events = read_jsonl_events(&agent_root.episodic_jsonl())?;
    Ok(Some(Committed {
        reader,
        indexed,
        events,
    }))
}

impl Committed {
    fn coverage(&self) -> IndexCoverage {
        let diff = diff(&self.events, &self.indexed);
        IndexCoverage {
            present: true,
            missing: diff.missing.len(),
            not_in_log: diff.not_in_log.len() + diff.malformed.len(),
            duplicated: diff.duplicated.len(),
        }
    }
}

/// Compare the episodic log with the committed index for `agent_root`.
///
/// Opens the index read-only: no writer and no project lock, so it is safe
/// beside a live daemon. It sees the last commit, not a writer's uncommitted
/// batch. It compares ids only; [`assess_index`] also compares content.
pub fn assess_index_coverage(agent_root: &AgentRoot) -> Result<IndexCoverage, IndexError> {
    Ok(read_committed(agent_root)?
        .map(|committed| committed.coverage())
        .unwrap_or_default())
}

/// [`assess_index_coverage`], plus the content check (DRM-118).
///
/// For each log id whose last copy (the copy the set difference uses) has
/// exactly one alive document, it compares the five fields recall reads, as
/// `add_document` writes them: `content` and `skill_action` as strings, the
/// timestamp in whole seconds, and pain and importance as `f64` bits. A
/// document with no value for a fast field counts as changed. Missing,
/// duplicated and index-only ids are counted by the set difference only.
///
/// The same read-only open as [`assess_index_coverage`]: no writer and no
/// lock. It reads every alive document's stored fields once.
pub fn assess_index(agent_root: &AgentRoot) -> Result<IndexAssessment, IndexError> {
    let Some(committed) = read_committed(agent_root)? else {
        return Ok(IndexAssessment::default());
    };
    let content = content_drift(&committed.reader, &committed.events, &committed.indexed)
        .map_err(tantivy_to_index)?;
    Ok(IndexAssessment {
        coverage: committed.coverage(),
        content,
    })
}

/// The content check: visit each segment's alive documents once, and compare
/// each `evt_` document whose id has one alive document with the log's last
/// copy of that id.
fn content_drift(
    reader: &IndexReader,
    log: &[AgentLearning],
    indexed: &Indexed,
) -> tantivy::Result<ContentDrift> {
    // The last copy of each id, by log position, for ids with one alive doc.
    let mut last: HashMap<IdKey, usize> = HashMap::with_capacity(log.len());
    for (i, event) in log.iter().enumerate() {
        last.insert(key_of(event), i);
    }
    last.retain(|key, _| indexed.alive.get(key).copied() == Some(1));

    let searcher = reader.searcher();
    let schema = searcher.schema();
    let event_id = schema.get_field(EVENT_ID_FIELD)?;
    let content = schema.get_field(CONTENT_FIELD)?;
    let skill_action = schema.get_field(SKILL_ACTION_FIELD)?;

    let mut changed: Vec<usize> = Vec::new();
    for segment in searcher.segment_readers() {
        let ff = segment.fast_fields();
        let timestamp_col = ff.u64(TIMESTAMP_SEC_FIELD)?;
        let pain_col = ff.f64(PAIN_FIELD)?;
        let importance_col = ff.f64(IMPORTANCE_FIELD)?;
        // Alive ids are read in order, so one cached block suffices.
        let store = segment.get_store_reader(1)?;
        for doc in segment.doc_ids_alive() {
            let stored: TantivyDocument = store.get(doc)?;
            // A missing stored string reads as "", as recall hydrates it.
            let text = |field| {
                stored
                    .get_first(field)
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            };
            let Some(body) = text(event_id).strip_prefix("evt_") else {
                continue;
            };
            let Ok(key) = <IdKey>::try_from(body.as_bytes()) else {
                continue;
            };
            let Some(&i) = last.get(&key) else {
                continue;
            };
            let event = &log[i];
            let same = text(content) == event.content
                && text(skill_action) == event.skill_action
                && timestamp_col.first(doc) == Some(event.timestamp.timestamp() as u64)
                && pain_col.first(doc).map(f64::to_bits) == Some(f64::from(event.pain).to_bits())
                && importance_col.first(doc).map(f64::to_bits)
                    == Some(f64::from(event.importance).to_bits());
            if !same {
                changed.push(i);
            }
        }
    }
    changed.sort_unstable();
    Ok(ContentDrift {
        changed: changed.len(),
        first_ids: changed
            .iter()
            .take(FIRST_IDS)
            .map(|&i| log[i].id.as_str().to_string())
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{build_schema, Layer};
    use chrono::DateTime;
    use dreamd_protocol::EventId;
    use tantivy::collector::Count;
    use tantivy::query::{AllQuery, TermQuery};
    use tantivy::{doc, Index};

    struct Fixture {
        _dir: tempfile::TempDir,
        writer: IndexWriter<TantivyDocument>,
        reader: IndexReader,
        fields: SchemaFields,
    }

    /// An on-disk index with the production schema and a Manual reader.
    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let (schema, fields) = build_schema();
        let index = Index::create_in_dir(dir.path(), schema).unwrap();
        let writer = index.writer(15_000_000).unwrap();
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .unwrap();
        Fixture {
            _dir: dir,
            writer,
            reader,
            fields,
        }
    }

    /// `evt_` plus a 26-character body that ends in `n` as three digits.
    fn id(n: usize) -> String {
        format!("evt_01ARZ3NDEKTSV4RRFFQ69G5{n:03}")
    }

    fn ev(n: usize) -> AgentLearning {
        AgentLearning {
            x_source: None,
            schema_version: "1.0.0".to_string(),
            id: EventId::parse(&id(n)).unwrap(),
            timestamp: DateTime::from_timestamp(1_780_000_000, 0).unwrap(),
            pain: 6.0,
            importance: 6.0,
            pinned: false,
            skill_action: "rust::eh".to_string(),
            source_harness: "test-harness".to_string(),
            content: format!("event {n}"),
        }
    }

    fn evs(ns: impl IntoIterator<Item = usize>) -> Vec<AgentLearning> {
        ns.into_iter().map(ev).collect()
    }

    impl Fixture {
        fn index(&mut self, events: &[AgentLearning]) {
            for event in events {
                add_document(&mut self.writer, &self.fields, event).unwrap();
            }
            self.writer.commit().unwrap();
        }

        fn cover(&mut self, log: &[AgentLearning]) -> CoverageReport {
            let report = cover(&mut self.writer, &self.fields, &self.reader, log).unwrap();
            self.writer.commit().unwrap();
            self.reader.reload().unwrap();
            report
        }

        /// Alive documents whose `event_id` is `term`, by a term query.
        fn alive(&self, term: &str) -> usize {
            let query = TermQuery::new(
                Term::from_field_text(self.fields.event_id, term),
                IndexRecordOption::Basic,
            );
            self.reader.searcher().search(&query, &Count).unwrap()
        }

        fn total(&self) -> usize {
            self.reader.searcher().search(&AllQuery, &Count).unwrap()
        }
    }

    #[test]
    fn cover_adds_log_ids_missing_from_the_index() {
        let mut f = fixture();
        f.index(&evs([0]));

        let report = f.cover(&evs([0, 1, 2]));

        assert_eq!(
            report,
            CoverageReport {
                added: 2,
                ..Default::default()
            }
        );
        assert_eq!(
            (f.alive(&id(0)), f.alive(&id(1)), f.alive(&id(2))),
            (1, 1, 1)
        );
    }

    #[test]
    fn cover_deletes_indexed_ids_not_in_the_log() {
        let mut f = fixture();
        f.index(&evs([0, 1, 2]));

        let report = f.cover(&evs([0, 1]));

        assert_eq!(
            report,
            CoverageReport {
                deleted: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            f.alive(&id(2)),
            0,
            "an id the log lacks must leave the index"
        );
        assert_eq!(f.total(), 2);
    }

    #[test]
    fn cover_heals_an_id_with_two_alive_docs() {
        let mut f = fixture();
        f.index(&evs([0]));
        // A second document for the same id, past the upsert.
        let fields = f.fields;
        f.writer
            .add_document(doc!(
                fields.content => "a duplicate the upsert never saw",
                fields.layer => Layer::Episodic.as_str(),
                fields.event_id => id(0),
            ))
            .unwrap();
        f.writer.commit().unwrap();
        f.reader.reload().unwrap();
        assert_eq!(f.alive(&id(0)), 2, "precondition: two alive docs");

        let report = f.cover(&evs([0]));

        assert_eq!(
            report,
            CoverageReport {
                healed: 1,
                ..Default::default()
            }
        );
        assert_eq!(f.alive(&id(0)), 1);
    }

    /// The upsert inside one commit leaves a deleted posting for the id in that
    /// segment. Only alive postings count.
    #[test]
    fn cover_adds_nothing_when_the_index_matches_the_log() {
        let mut f = fixture();
        let log = evs([0, 1]);
        add_document(&mut f.writer, &f.fields, &log[0]).unwrap();
        add_document(&mut f.writer, &f.fields, &log[0]).unwrap();
        add_document(&mut f.writer, &f.fields, &log[1]).unwrap();
        f.writer.commit().unwrap();

        let report = f.cover(&log);

        assert_eq!(report, CoverageReport::default());
        assert_eq!((f.alive(&id(0)), f.alive(&id(1))), (1, 1));
    }

    #[test]
    fn cover_leaves_lesson_docs_alone() {
        let mut f = fixture();
        let log = evs([0]);
        f.index(&log);
        let lesson = format!("lsn_{}", id(0));
        let fields = f.fields;
        f.writer
            .add_document(doc!(
                fields.content => "a lesson",
                fields.layer => Layer::Semantic.as_str(),
                fields.event_id => lesson.clone(),
            ))
            .unwrap();
        f.writer.commit().unwrap();

        let report = f.cover(&log);

        assert_eq!(report, CoverageReport::default());
        assert_eq!(f.alive(&lesson), 1, "a lesson doc is not an episodic id");
    }

    #[test]
    fn cover_keeps_docs_when_the_log_is_empty() {
        let mut f = fixture();
        f.index(&evs([0, 1, 2]));

        let report = f.cover(&[]);

        assert_eq!(
            report,
            CoverageReport {
                deletes_skipped: 3,
                ..Default::default()
            }
        );
        assert_eq!(f.total(), 3, "an empty log must not empty the index");
    }

    #[test]
    fn cover_keeps_docs_when_most_of_the_index_would_go() {
        let mut f = fixture();
        f.index(&evs(0..100));

        let report = f.cover(&evs(0..10));

        assert_eq!(
            report,
            CoverageReport {
                deletes_skipped: 90,
                ..Default::default()
            }
        );
        assert_eq!(f.total(), 100, "90 of 100 ids is a mass delete");
    }

    /// A project store whose log is `log` and whose committed index holds
    /// `indexed` through `add_document`. The log is written first (drift entry
    /// `index-fixtures-must-write-the-log-first`).
    fn store(log: &[AgentLearning], indexed: &[AgentLearning]) -> (tempfile::TempDir, AgentRoot) {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let jsonl = root.episodic_jsonl();
        std::fs::create_dir_all(jsonl.parent().unwrap()).unwrap();
        let lines: String = log
            .iter()
            .map(|e| format!("{}\n", serde_json::to_string(e).unwrap()))
            .collect();
        std::fs::write(&jsonl, lines).unwrap();

        let index_dir = root.dreamd_dir().join(INDEX_DIR_NAME);
        std::fs::create_dir_all(&index_dir).unwrap();
        let (schema, fields) = build_schema();
        let index = Index::create_in_dir(&index_dir, schema).unwrap();
        let mut writer: IndexWriter<TantivyDocument> = index.writer(15_000_000).unwrap();
        for event in indexed {
            add_document(&mut writer, &fields, event).unwrap();
        }
        writer.commit().unwrap();
        (dir, root)
    }

    fn content_of(log: &[AgentLearning], indexed: &[AgentLearning]) -> ContentDrift {
        let (_dir, root) = store(log, indexed);
        assess_index(&root).unwrap().content
    }

    /// DRM-118 test 1: one change per row, to each field recall reads.
    #[test]
    fn each_indexed_field_is_compared() {
        type Edit = fn(&mut AgentLearning);
        let rows: [(&str, Edit); 5] = [
            ("content", |e| e.content = "use port 6543".to_string()),
            ("skill_action", |e| {
                e.skill_action = "rust::other".to_string()
            }),
            ("timestamp + 1 s", |e| {
                e.timestamp += chrono::Duration::seconds(1);
            }),
            ("pain", |e| e.pain = 10.0),
            ("importance", |e| e.importance = 1.5),
        ];
        for (name, edit) in rows {
            let indexed = evs([0, 1]);
            let mut log = indexed.clone();
            edit(&mut log[1]);

            let content = content_of(&log, &indexed);

            assert_eq!(
                content,
                ContentDrift {
                    changed: 1,
                    first_ids: vec![id(1)],
                },
                "row {name}"
            );
        }
    }

    /// DRM-118 test 2: what the index does not hold, or holds rounded, is
    /// not a change.
    #[test]
    fn what_the_index_does_not_hold_is_not_compared() {
        type Edit = fn(&mut AgentLearning);
        let rows: [(&str, Edit); 3] = [
            ("timestamp under one second", |e| {
                e.timestamp += chrono::Duration::milliseconds(900);
            }),
            ("source_harness", |e| {
                e.source_harness = "cursor".to_string()
            }),
            ("pinned", |e| e.pinned = true),
        ];
        for (name, edit) in rows {
            let indexed = evs([0, 1]);
            let mut log = indexed.clone();
            edit(&mut log[1]);

            let (_dir, root) = store(&log, &indexed);
            let assessment = assess_index(&root).unwrap();

            assert_eq!(assessment.content, ContentDrift::default(), "row {name}");
            assert_eq!(
                assessment.coverage,
                IndexCoverage {
                    present: true,
                    ..Default::default()
                },
                "row {name}"
            );
        }
    }

    /// DRM-118 test 3: missing and duplicated ids are counted by the set
    /// difference only, and the log's last copy of an id is the one compared.
    #[test]
    fn missing_duplicated_and_last_copy() {
        // Id 1 is missing from the index; id 2 has two alive documents. The
        // index's copies of both differ from the log.
        let log = evs([0, 1, 2]);
        let mut stale = log.clone();
        for event in &mut stale {
            event.content = format!("{} (old)", event.content);
        }
        let (_dir, root) = store(&log, &[log[0].clone()]);
        {
            let index_dir = root.dreamd_dir().join(INDEX_DIR_NAME);
            let index = Index::open_in_dir(&index_dir).unwrap();
            let (_, fields) = build_schema();
            let mut writer: IndexWriter<TantivyDocument> = index.writer(15_000_000).unwrap();
            // Past the upsert: two alive documents for id 2.
            for _ in 0..2 {
                writer
                    .add_document(doc!(
                        fields.content => stale[2].content.clone(),
                        fields.timestamp_sec => stale[2].timestamp.timestamp() as u64,
                        fields.pain => f64::from(stale[2].pain),
                        fields.importance => f64::from(stale[2].importance),
                        fields.layer => Layer::Episodic.as_str(),
                        fields.event_id => id(2),
                        fields.skill_action => stale[2].skill_action.clone(),
                    ))
                    .unwrap();
            }
            writer.commit().unwrap();
        }

        let assessment = assess_index(&root).unwrap();

        assert_eq!(
            assessment,
            IndexAssessment {
                coverage: IndexCoverage {
                    present: true,
                    missing: 1,
                    not_in_log: 0,
                    duplicated: 1,
                },
                content: ContentDrift::default(),
            }
        );

        // Two copies of id 0 in the log: the index holds the first, the last
        // differs.
        let first = ev(0);
        let mut last = ev(0);
        last.content = "the corrected copy".to_string();
        let content = content_of(&[first.clone(), last], &[first]);
        assert_eq!(
            content,
            ContentDrift {
                changed: 1,
                first_ids: vec![id(0)],
            }
        );
    }

    /// DRM-118 test 4: the count is every changed record, and the ids are the
    /// first three in log order, not index order.
    #[test]
    fn first_ids_are_the_first_three_in_log_order() {
        let indexed = evs(0..6);
        // The log lists ids 5 down to 0, so log order is not id order.
        let mut log: Vec<AgentLearning> = indexed.iter().rev().cloned().collect();
        for event in log.iter_mut().take(5) {
            event.pain = 9.0;
        }

        let content = content_of(&log, &indexed);

        assert_eq!(
            content,
            ContentDrift {
                changed: 5,
                first_ids: vec![id(5), id(4), id(3)],
            }
        );
    }

    #[test]
    fn assess_index_coverage_is_absent_without_meta_json() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let index_dir = root.dreamd_dir().join(INDEX_DIR_NAME);
        std::fs::create_dir_all(&index_dir).unwrap();
        std::fs::write(index_dir.join("junk.seg"), b"not an index").unwrap();

        let coverage = assess_index_coverage(&root).unwrap();

        assert_eq!(coverage, IndexCoverage::default());
        assert!(!coverage.present);
    }
}

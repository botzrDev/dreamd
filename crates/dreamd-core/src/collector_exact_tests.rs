//! Exact recall (DMD-10): BM25 alone over the live index and the decay
//! archive.

use std::collections::HashMap;

use chrono::{TimeZone, Utc};
use dreamd_protocol::{AgentLearning, EventId};
use tantivy::{Index, IndexWriter, ReloadPolicy, TantivyDocument};

use super::*;
use crate::index::{build_schema, episodic_document};

const DAY: i64 = 86_400;
const NOW_SEC: i64 = 1_750_000_000;

fn eid(suffix: char) -> EventId {
    EventId::parse(&format!("evt_01ARZ3NDEKTSV4RRFFQ69G5FA{suffix}")).expect("event id")
}

fn learning(suffix: char, content: &str, age_days: i64) -> AgentLearning {
    AgentLearning {
        x_source: None,
        schema_version: "1.0.0".to_string(),
        id: eid(suffix),
        timestamp: Utc
            .timestamp_opt(NOW_SEC - age_days * DAY, 0)
            .single()
            .expect("timestamp"),
        pain: 5.0,
        importance: 5.0,
        pinned: false,
        skill_action: "rust::test".to_string(),
        source_harness: "claude-code".to_string(),
        content: content.to_string(),
    }
}

/// The live index for `rows`, as the indexer builds it.
fn live(rows: &[AgentLearning]) -> RecallReader {
    let (schema, fields) = build_schema();
    let index = Index::create_in_ram(schema);
    let mut writer: IndexWriter<TantivyDocument> = index
        .writer_with_num_threads(1, 15_000_000)
        .expect("writer");
    for row in rows {
        writer
            .add_document(episodic_document(&fields, row))
            .expect("add");
    }
    writer.commit().expect("commit");
    RecallReader::open(&index, ReloadPolicy::Manual).expect("reader")
}

fn archive(rows: &[AgentLearning]) -> ArchiveIndex {
    let (_, fields) = build_schema();
    ArchiveIndex::build(&fields, rows.iter()).expect("archive")
}

fn exact(reader: &RecallReader, archive: &ArchiveIndex, query: &str) -> Vec<RecallResult> {
    let (_, fields) = build_schema();
    recall_exact(
        reader,
        archive,
        &fields,
        query,
        10,
        &RecallExclusion::default(),
    )
    .expect("exact recall")
}

fn ids(hits: &[RecallResult]) -> Vec<&str> {
    hits.iter().map(|h| h.event_id.as_str()).collect()
}

/// Acceptance: an unpinned event 100 days old that decay archived comes back
/// from exact recall for a query that matches it, marked archived with its
/// original id, and not from default recall.
#[test]
fn an_event_decay_archived_comes_back_from_exact_recall_only() {
    let old = learning(
        'A',
        "the staging database password rotates on tuesdays",
        100,
    );
    let fresh = learning('B', "tuesdays are for the release train", 1);
    let raw = crate::episodic::raw_lines(
        format!(
            "{}\n{}\n",
            serde_json::to_string(&old).unwrap(),
            serde_json::to_string(&fresh).unwrap()
        )
        .as_bytes(),
    );
    // The decay pruner's own decision and archive bytes.
    let plan = crate::decay::plan_decay(&raw, &HashMap::new(), NOW_SEC);
    assert_eq!(plan.decayed_ids, vec![old.id.clone()]);
    let archive_bytes = crate::decay::merge_archive(None, &plan.archived);
    let archived: Vec<AgentLearning> = crate::episodic::raw_lines(&archive_bytes)
        .into_iter()
        .filter_map(|line| line.parsed)
        .collect();

    // The live index holds what the log kept.
    let reader = live(std::slice::from_ref(&fresh));
    let (_, fields) = build_schema();
    let default = recall(&reader, &fields, "staging database password", 10, NOW_SEC).unwrap();
    assert!(default.iter().all(|h| h.event_id != old.id.as_str()));

    let hits = exact(&reader, &archive(&archived), "staging database password");
    assert_eq!(ids(&hits), vec![old.id.as_str()]);
    assert!(hits[0].archived);
    assert_eq!(hits[0].salience, 1.0);
    assert_eq!(hits[0].score, hits[0].bm25);
    assert_eq!(hits[0].content, old.content);
}

/// Acceptance: two events with equal BM25 and different ages rank the same.
#[test]
fn equal_bm25_ranks_the_same_whatever_the_age() {
    let young = learning('A', "rotate the signing key yearly", 1);
    let old = learning('B', "rotate the signing key yearly", 400);
    let reader = live(&[young.clone(), old.clone()]);
    let hits = exact(&reader, &archive(&[]), "signing key");
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].score, hits[1].score);
    // Ties go by id (DRM-110), not by age.
    assert_eq!(ids(&hits), vec![young.id.as_str(), old.id.as_str()]);

    // Default recall still prefers the young one by far.
    let (_, fields) = build_schema();
    let default = recall(&reader, &fields, "signing key", 10, NOW_SEC).unwrap();
    assert!(default[0].score > default[1].score * 100.0);
}

/// A live hit and an archived hit with the same text score the same: the
/// BM25 statistics cover both indexes.
#[test]
fn a_live_and_an_archived_twin_score_the_same() {
    let live_row = learning('A', "cargo deny flags the ring advisory", 3);
    let archived_row = learning('B', "cargo deny flags the ring advisory", 200);
    let other = learning('C', "ring buffers in the indexer", 5);
    let reader = live(&[live_row.clone(), other]);
    let hits = exact(
        &reader,
        &archive(std::slice::from_ref(&archived_row)),
        "cargo deny advisory",
    );
    assert_eq!(
        ids(&hits),
        vec![live_row.id.as_str(), archived_row.id.as_str()]
    );
    assert_eq!(hits[0].score, hits[1].score);
    assert!(!hits[0].archived && hits[1].archived);
}

/// An archived id the live index still holds is answered once, by its live
/// hit.
#[test]
fn an_id_in_both_is_answered_by_the_live_hit() {
    let row = learning('A', "pin the tokio version", 120);
    let reader = live(std::slice::from_ref(&row));
    let hits = exact(
        &reader,
        &archive(std::slice::from_ref(&row)),
        "tokio version",
    );
    assert_eq!(ids(&hits), vec![row.id.as_str()]);
    assert!(!hits[0].archived);
}

/// The exclusion drops archived ids too.
#[test]
fn the_exclusion_reaches_the_archive() {
    let row = learning('A', "pin the tokio version", 120);
    let reader = live(&[]);
    let (_, fields) = build_schema();
    let exclusion = RecallExclusion {
        ids: vec![row.id.as_str().to_string()],
        cluster_prefixes: Vec::new(),
    };
    let hits = recall_exact(
        &reader,
        &archive(&[row]),
        &fields,
        "tokio version",
        10,
        &exclusion,
    )
    .unwrap();
    assert!(hits.is_empty());
}

/// Acceptance: default recall is unchanged. `recall_in_mode` in the default
/// mode is `recall_excluding`, hit for hit and bit for bit, with an archive
/// on disk that it does not read.
#[test]
fn the_default_mode_is_the_recall_it_always_was() {
    let dir = tempfile::tempdir().unwrap();
    let root = crate::layout::AgentRoot::new(dir.path());
    std::fs::create_dir_all(root.snapshots_dir()).unwrap();
    let archived = learning('Z', "tokio runtime shutdown order", 300);
    std::fs::write(
        root.snapshot_file("2025-01-01"),
        format!("{}\n", serde_json::to_string(&archived).unwrap()),
    )
    .unwrap();
    let reader = live(&[
        learning('A', "tokio runtime shutdown order matters", 2),
        learning('B', "runtime panics in tests", 40),
        learning('C', "shutdown hooks run in reverse order", 9),
    ]);
    let (_, fields) = build_schema();
    for query in ["tokio runtime", "shutdown order", "runtime panics shutdown"] {
        let want = recall_excluding(
            &reader,
            &fields,
            query,
            10,
            &RecallExclusion::default(),
            NOW_SEC,
        )
        .unwrap();
        let got = recall_in_mode(
            &reader,
            &root,
            &fields,
            query,
            10,
            &RecallExclusion::default(),
            NOW_SEC,
            RecallMode::Default,
        )
        .unwrap();
        assert_eq!(got, want, "{query}");
        assert!(got.iter().all(|h| !h.archived));
    }
    // And the exact mode reads the archive file.
    let got = recall_in_mode(
        &reader,
        &root,
        &fields,
        "tokio runtime shutdown order",
        10,
        &RecallExclusion::default(),
        NOW_SEC,
        RecallMode::Exact,
    )
    .unwrap();
    assert!(got
        .iter()
        .any(|h| h.event_id == archived.id.as_str() && h.archived));
}

/// No archive directory is an empty archive.
#[test]
fn a_missing_archive_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let root = crate::layout::AgentRoot::new(dir.path());
    let (_, fields) = build_schema();
    let archive = ArchiveIndex::load(&root, &fields).unwrap();
    let reader = live(&[learning('A', "only live", 1)]);
    assert_eq!(
        ids(&exact(&reader, &archive, "live")),
        vec![eid('A').as_str()]
    );
}

#[test]
fn modes_parse_by_name() {
    assert_eq!(RecallMode::parse("exact"), Ok(RecallMode::Exact));
    assert_eq!(RecallMode::parse("default"), Ok(RecallMode::Default));
    assert_eq!(RecallMode::default(), RecallMode::Default);
    let err = RecallMode::parse("fuzzy").unwrap_err();
    assert!(err.contains("\"default\" or \"exact\""), "{err}");
    assert_eq!(RecallMode::Exact.as_str(), "exact");
}

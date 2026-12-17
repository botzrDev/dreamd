//! BZR-1242 — Criterion benchmarks for recall with the recurrence table.
//!
//! The corpus has the same content shape and query as `benches/recall.rs`, plus
//! realistic keys: 120 three-segment `skill_action`s under 6 first segments,
//! assigned with a deterministic skew so the most common key holds about 20%
//! of the docs, and about 1% `layer:semantic` lesson docs keyed at two-segment
//! prefixes.
//!
//! - `recall_subtree`: `recall` over a `RecallReader` whose table is warmed
//!   before measurement. The gate is a 10k P50 under 1 ms.
//! - `recurrence_cold`: a fresh `RecurrenceWarmer` builds the table for the
//!   whole searcher. Informational: the cost of a first warm.
//! - `recall_tiers` (DMD-11): what each recall adds to compute the source
//!   tiers of its `k = 10` hits, from the cached source index: `none` when no
//!   hit has a pointer, `cited` when every hit has a code pointer that
//!   resolves, each a different span (one repository open, ten tree reads
//!   and span hashes). Add it to
//!   `recall_subtree` for the cost of a recall with tiers.

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion};
use dreamd_core::index::{build_schema, Layer, SchemaFields};
use dreamd_core::recurrence::RecurrenceWarmer;
use dreamd_core::{recall, RecallReader};
use std::hint::black_box;
use tantivy::{doc, IndexWriter, ReloadPolicy, TantivyDocument};

/// Reference timestamp (seconds) used as "now" for salience decay.
/// Fixed so benchmark results are stable across re-runs.
const NOW_SEC: i64 = 1_748_000_000;

const LANGUAGES: [&str; 6] = ["rust", "go", "python", "typescript", "java", "ruby"];
const AREAS: [&str; 5] = ["error_handling", "async", "testing", "build", "io"];
const ACTIONS: [&str; 4] = ["retry", "timeout", "rejection", "config"];
const KEYS: usize = LANGUAGES.len() * AREAS.len() * ACTIONS.len();

/// The `rank`-th key, `language::area::action`.
fn key(rank: usize) -> [&'static str; 3] {
    [
        LANGUAGES[rank % LANGUAGES.len()],
        AREAS[(rank / LANGUAGES.len()) % AREAS.len()],
        ACTIONS[rank / (LANGUAGES.len() * AREAS.len())],
    ]
}

/// A skewed rank for doc `i`: `u` steps through [0, 1) in a fixed order, and
/// `floor(KEYS · u³)` gives rank 0 about 20% of the docs and every rank at
/// least two in each block of 1,000.
fn rank(i: usize) -> usize {
    let u = ((i * 761) % 1000) as f64 / 1000.0;
    ((KEYS as f64) * u.powi(3)) as usize
}

fn build_corpus(n: usize) -> (tantivy::Index, SchemaFields) {
    let (schema, fields) = build_schema();
    let index = tantivy::Index::create_in_ram(schema);
    // 50 MB heap — matches the production writer budget (`WRITER_HEAP_BYTES`).
    let mut writer: IndexWriter<TantivyDocument> = index.writer(50_000_000).unwrap();

    for i in 0..n {
        let age_secs = (i as u64 % 90) * 86_400;
        let ts = (NOW_SEC as u64).saturating_sub(age_secs);
        let [language, area, action] = key(rank(i));
        // One doc in 100 is a lesson, keyed at its two-segment prefix.
        let (layer, event_id, skill_action) = if i % 100 == 99 {
            (
                Layer::Semantic,
                format!("lsn_evt_BENCH{i:026}"),
                format!("{language}::{area}"),
            )
        } else {
            (
                Layer::Episodic,
                format!("evt_BENCH{i:026}"),
                format!("{language}::{area}::{action}"),
            )
        };
        writer
            .add_document(doc!(
                fields.content           => format!("rust error handling tokio async {i}"),
                fields.timestamp_sec     => ts,
                fields.pain              => ((i % 10) as f64 + 1.0),
                fields.importance        => ((i % 10) as f64 + 1.0),
                fields.recurrence        => 0u64,
                fields.layer             => layer.as_str().to_string(),
                fields.last_updated_sec  => ts,
                fields.cited_event_count => 0u64,
                fields.event_id          => event_id,
                fields.skill_action      => skill_action,
            ))
            .unwrap();
    }
    writer.commit().unwrap();
    (index, fields)
}

fn bench_recall_subtree(c: &mut Criterion) {
    let mut group = c.benchmark_group("recall_subtree");

    for &n in &[1_000_usize, 10_000, 100_000] {
        let (index, fields) = build_corpus(n);
        // Opening the reader warms the table for the committed corpus; the
        // explicit read below only confirms it is there.
        let reader = RecallReader::open(&index, ReloadPolicy::OnCommitWithDelay).unwrap();
        reader.recurrence(&reader.searcher()).unwrap();

        group.bench_with_input(BenchmarkId::new("n", n), &n, |b, _| {
            b.iter(|| {
                let results = recall(
                    black_box(&reader),
                    black_box(&fields),
                    black_box("rust error"),
                    black_box(10),
                    black_box(NOW_SEC),
                )
                .unwrap();
                black_box(results);
            });
        });
    }

    group.finish();
}

fn bench_recurrence_cold(c: &mut Criterion) {
    let mut group = c.benchmark_group("recurrence_cold");

    for &n in &[10_000_usize, 100_000] {
        let (index, _) = build_corpus(n);
        let reader = RecallReader::open(&index, ReloadPolicy::OnCommitWithDelay).unwrap();
        let searcher = reader.searcher();

        group.bench_with_input(BenchmarkId::new("n", n), &n, |b, _| {
            b.iter(|| {
                let warmer = RecurrenceWarmer::new(&index.schema()).unwrap();
                black_box(warmer.tables(black_box(&searcher)).unwrap());
            });
        });
    }

    group.finish();
}

/// A git project with one committed file and a log of ten events; with
/// `pointers`, each cites its own two lines of that file.
fn tier_store(pointers: bool) -> (tempfile::TempDir, dreamd_core::AgentRoot, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let repo = git2::Repository::init(dir.path()).unwrap();
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    std::fs::write(dir.path().join("lib.rs"), &body).unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("lib.rs")).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("b", "b@example.invalid").unwrap();
    let commit = repo
        .commit(Some("HEAD"), &sig, &sig, "bench", &tree, &[])
        .unwrap()
        .to_string();
    let root = dreamd_core::AgentRoot::new(dir.path());
    std::fs::create_dir_all(root.episodic_dir()).unwrap();
    let mut log = String::new();
    let mut ids = Vec::new();
    for i in 0..10 {
        let id = format!("evt_01ARZ3NDEKTSV4RRFFQ69G5F{i:02}");
        let sha = dreamd_core::sources::sha256_hex(
            dreamd_core::sources::span(body.as_bytes(), (i + 1, i + 2)).unwrap(),
        );
        let (a, z) = (i + 1, i + 2);
        let pointer = if pointers {
            format!(
                r#","x_source":{{"kind":"code","commit":"{commit}","path":"lib.rs","lines":"{a}-{z}","sha256":"{sha}"}}"#
            )
        } else {
            String::new()
        };
        log.push_str(&format!(
            r#"{{"schema_version":"1.0.0","id":"{id}","timestamp":"2026-01-01T00:00:00Z","pain":5,"importance":5,"pinned":false,"skill_action":"rust::bench","source_harness":"bench","content":"bench {i}"{pointer}}}"#
        ));
        log.push('\n');
        ids.push(id);
    }
    std::fs::write(root.episodic_jsonl(), log).unwrap();
    (dir, root, ids)
}

fn bench_recall_tiers(c: &mut Criterion) {
    let mut group = c.benchmark_group("recall_tiers");
    for (name, pointers) in [("none", false), ("cited", true)] {
        let (_dir, root, ids) = tier_store(pointers);
        let resolved = dreamd_core::sources::cached(&root)
            .unwrap()
            .resolve(ids.iter().map(String::as_str));
        let want = if pointers {
            dreamd_core::sources::Tier::Cited
        } else {
            dreamd_core::sources::Tier::Reported
        };
        assert!(resolved.iter().all(|r| r.tier == want), "{resolved:?}");
        group.bench_function(name, |b| {
            b.iter(|| {
                let index = dreamd_core::sources::cached(black_box(&root)).unwrap();
                black_box(index.resolve(ids.iter().map(String::as_str)));
            });
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_recall_subtree,
    bench_recurrence_cold,
    bench_recall_tiers
);
criterion_main!(benches);

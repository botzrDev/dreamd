#![cfg(unix)]

//! WEG-12 — concurrency torture test (1000 concurrent appends).
//!
//! Fans out 1000 concurrent `AppendLearning` messages against a live in-process
//! [`MemoryCoordinator`] (the single-writer actor) and asserts durable JSONL
//! integrity: exact line count, every line parseable, all minted ids unique, and
//! no torn tail. Runs both a small and a near-4-KiB "large" payload, each under a
//! wall-clock budget (see `BUDGET_*` — WEG-511 widened the large budget after
//! loaded CI runners flaked the 10s gate while durability still held).
//!
//! Locked to the direct coordinator channel rather than the HTTP learn endpoint:
//! the Supervisor's HTTP ingress uses a `try_send` with a 100 ms timeout and a
//! capacity-256 channel, so a naïve 1000-way HTTP hammer races into `503 Full`
//! and cannot assert "exactly 1000 lines". A direct `mpsc::Sender::send().await`
//! backpressures cleanly while still exercising the full serialize → `\n` →
//! 4 KiB check → `write_all` → `sync_data` durable-write path inside
//! `handle_append`.
//!
//! [`MemoryCoordinator`]: dreamd_core::coordinator::MemoryCoordinator

use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use dreamd_core::coordinator::{MemoryCoordinator, MemoryCoordinatorMsg};
use dreamd_core::episodic::{self, MAX_LEARNING_LINE_BYTES};
use dreamd_protocol::{AgentLearning, EventId};
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

/// Concurrent appends per case.
const N: usize = 1000;

/// Canonical all-uppercase Crockford ULID example, used only as a parseable
/// placeholder `id`. The coordinator overwrites `id`, `schema_version`, and
/// `timestamp` on every durable append.
const SAMPLE_ULID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

/// Wall-clock budget for the small-payload 1000-way fan-out.
const BUDGET_SMALL: Duration = Duration::from_secs(10);

/// Wall-clock budget for the near-4-KiB payload fan-out.
///
/// WEG-511: the hard gate is durability (`assert_jsonl_intact`). About
/// 4 KiB × 1000 fsynced appends contend with the rest of the `cargo test`
/// matrix, and a shared 10s budget flaked on loaded CI runners with no code
/// change. 60s keeps a regression signal without reddening main on runner
/// starvation.
const BUDGET_LARGE: Duration = Duration::from_secs(60);

/// Serialize the two torture cases so they do not starve each other when
/// cargo's default test harness runs this binary with multiple threads.
static TORTURE_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

fn placeholder_id() -> EventId {
    EventId::parse(&format!("evt_{SAMPLE_ULID}")).expect("placeholder EventId parses")
}

fn learning(content: String) -> AgentLearning {
    AgentLearning {
        x_source: None,
        schema_version: "1.0.0".to_string(),
        id: placeholder_id(),
        timestamp: DateTime::parse_from_rfc3339("2026-05-13T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc),
        pain: 5.0,
        importance: 5.0,
        pinned: false,
        skill_action: "rust::concurrency::torture".to_string(),
        source_harness: "weg12-torture".to_string(),
        content,
    }
}

async fn spawn_coord(
    jsonl: &Path,
    root: &Path,
) -> (
    mpsc::Sender<MemoryCoordinatorMsg>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = mpsc::channel(256);
    let coord = MemoryCoordinator::open_at(jsonl, root, rx, None).expect("open coordinator");
    let handle = tokio::spawn(coord.run());
    (tx, handle)
}

/// Fan out `N` concurrent appends of `content`, awaiting every durable ack.
/// Asserts each append was a fresh write (never a dedup hit) and that all `N`
/// minted `EventId`s are unique. Returns the fan-out wall-clock elapsed.
async fn fanout(tx: &mpsc::Sender<MemoryCoordinatorMsg>, content: String) -> Duration {
    let start = Instant::now();
    let mut set = JoinSet::new();
    for _ in 0..N {
        let tx = tx.clone();
        let learning = learning(content.clone());
        set.spawn(async move {
            let (resp_tx, resp_rx) = oneshot::channel();
            tx.send(MemoryCoordinatorMsg::AppendLearning {
                evidence: dreamd_core::labels::AppendEvidence::in_process(),
                learning,
                // Critical: a shared dedup key would collapse the line count via
                // the idempotency LRU. None guarantees 1000 distinct writes.
                client_dedup_key: None,
                response_tx: resp_tx,
            })
            .await
            .expect("send append");
            let outcome = resp_rx.await.expect("oneshot recv").expect("append ok");
            assert!(!outcome.deduplicated, "a None dedup key must never dedup");
            outcome.id
        });
    }

    let mut ids = HashSet::new();
    while let Some(res) = set.join_next().await {
        let id = res.expect("task joined");
        ids.insert(id.as_str().to_owned());
    }
    assert_eq!(ids.len(), N, "all minted EventIds must be unique");
    start.elapsed()
}

async fn shutdown(tx: mpsc::Sender<MemoryCoordinatorMsg>, handle: tokio::task::JoinHandle<()>) {
    let (sh_tx, sh_rx) = oneshot::channel();
    tx.send(MemoryCoordinatorMsg::Shutdown { response_tx: sh_tx })
        .await
        .expect("send shutdown");
    sh_rx.await.expect("shutdown ack");
    handle.await.expect("coordinator task joined");
}

/// Durable-integrity assertions (WEG-378 conventions): trailing `\n`, zero torn
/// bytes, zero malformed lines, exactly `N` valid records, and `N` unique ids.
/// Uses raw-byte checks plus `episodic::{assess_log_health, read_all}` — never
/// `str::lines()` alone, which drops the trailing-newline signal.
fn assert_jsonl_intact(path: &Path) {
    let raw = std::fs::read(path).expect("read jsonl");
    assert!(!raw.is_empty(), "file must not be empty");
    assert_eq!(*raw.last().unwrap(), b'\n', "file must end with a newline");

    let health = episodic::assess_log_health(path).expect("assess health");
    assert_eq!(health.valid_record_count, N, "exactly N durable records");
    assert_eq!(health.torn_tail_bytes, 0, "no torn tail");
    assert_eq!(health.malformed_line_count, 0, "no malformed lines");

    let records = episodic::read_all(path).expect("read_all");
    assert_eq!(records.len(), N, "read_all returns N records");
    let unique: HashSet<_> = records.iter().map(|r| r.id.as_str().to_owned()).collect();
    assert_eq!(unique.len(), N, "all persisted ids must be unique");
}

/// Build a "large" content body so the serialized line (including the trailing
/// `\n`) is just under `MAX_LEARNING_LINE_BYTES` and comfortably over 3 KiB.
/// Sized dynamically from the empty-content overhead, leaving headroom below the
/// cap because the coordinator overwrites `timestamp` with `Utc::now()`, whose
/// RFC3339 form can be longer than the fixture's placeholder timestamp.
fn large_content() -> String {
    let overhead = serde_json::to_string(&learning(String::new()))
        .expect("serialize probe")
        .len();
    // Target serialized-line length (incl. trailing '\n'), well below the 4096
    // cap so the real, longer minted timestamp still fits.
    const TARGET_LINE: usize = 4050;
    let content_len = TARGET_LINE - 1 - overhead; // -1 for the trailing '\n'
    "x".repeat(content_len)
}

#[tokio::test]
async fn concurrent_appends_small_payload_are_durable() {
    let _guard = TORTURE_LOCK.lock().await;
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    let jsonl = root.join("AGENT_LEARNINGS.jsonl");

    let (tx, handle) = spawn_coord(&jsonl, root).await;
    let elapsed = fanout(&tx, "weg12 torture: small payload body".to_string()).await;
    shutdown(tx, handle).await;

    assert_jsonl_intact(&jsonl);
    assert!(
        elapsed < BUDGET_SMALL,
        "small-payload fan-out took {elapsed:?}, over the {BUDGET_SMALL:?} budget"
    );
    println!("small-payload: {N} concurrent appends in {elapsed:?}");
}

#[tokio::test]
async fn concurrent_appends_large_payload_are_durable() {
    let _guard = TORTURE_LOCK.lock().await;
    let content = large_content();

    // Sizing guard: the measured serialized line + '\n' must fit the 4 KiB cap
    // and still be a meaningful near-cap "large" case (> 3000 bytes).
    let serialized_len = serde_json::to_string(&learning(content.clone()))
        .expect("serialize large")
        .len();
    let line_len = serialized_len + 1; // trailing '\n'
    assert!(
        line_len <= MAX_LEARNING_LINE_BYTES,
        "large line {line_len} exceeds MAX_LEARNING_LINE_BYTES {MAX_LEARNING_LINE_BYTES}"
    );
    assert!(
        line_len > 3000,
        "large line {line_len} should exceed 3000 to exercise a near-cap payload"
    );
    println!("large-payload: serialized line = {line_len} bytes (cap {MAX_LEARNING_LINE_BYTES})");

    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    let jsonl = root.join("AGENT_LEARNINGS.jsonl");

    let (tx, handle) = spawn_coord(&jsonl, root).await;
    let elapsed = fanout(&tx, content).await;
    shutdown(tx, handle).await;

    // Durability first (WEG-12 invariant). Wall-clock is a soft CI-load signal
    // with a widened budget (WEG-511) — never weaken the intact check below.
    assert_jsonl_intact(&jsonl);
    assert!(
        elapsed < BUDGET_LARGE,
        "large-payload fan-out took {elapsed:?}, over the {BUDGET_LARGE:?} budget"
    );
    println!("large-payload: {N} concurrent appends in {elapsed:?}");
}

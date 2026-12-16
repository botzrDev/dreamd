//! Per-project incremental Tantivy indexer (WEG-42).
//!
//! Wires the episodic JSONL at `<agent_root>/.agent/episodic/AGENT_LEARNINGS.jsonl`
//! into a per-project Tantivy index under `<agent_root>/.agent/.dreamd/index/`.
//!
//! **Coverage pass (BZR-1236).** Every open compares the log with the index as
//! sets of event ids ([`crate::server::index_coverage`]): it adds each log id
//! with no alive document, re-adds each id with more than one, and deletes
//! indexed ids the log does not hold (unless that would empty most of the
//! index). No watermark decides what to index, so a lost `index_progress.json`
//! re-adds nothing and an event merged in below the newest id is still indexed.
//! A running indexer runs the same pass on `IndexerMsg::Resync`.
//!
//! **Upsert.** Every episodic add deletes the `event_id` term first, so an id
//! never has two alive documents, whichever path added it.
//!
//! **Steady state.** The indexer task receives `IndexerMsg::Append` from the
//! `MemoryCoordinator` (WEG-7) after each successful `sync_data`, upserts it,
//! and commits on a wall-clock cadence ([`DEFAULT_COMMIT_CADENCE`], 5 seconds),
//! or sooner when a recall has appends ahead of it (`RecallFlusher`, BZR-1437).
//!
//! **One persist step.** Every commit, here and in the indexer task, is
//! `IndexerPersist::commit`: Tantivy commit, then a reload of the recall
//! reader, then `index_doc` ledger edges for the ids it covered, then the
//! watermark (the largest committed id) on disk. The recall reader is
//! `ReloadPolicy::Manual`: that reload is the only thing that moves it.
//!
//! **Lock-file behavior.** The on-disk `.tantivy-writer.lock` /
//! `.tantivy-meta.lock` files persist after SIGKILL but are not the gate —
//! the pinned Tantivy takes an `fs4` advisory flock, which the kernel releases
//! when the holder dies. Do not unlink them on startup or recovery: removing a
//! lock file another live process holds would let a second writer in.
//!
//! **Coordinator → indexer wiring.** The caller (`run_watch`,
//! `ProjectRuntime::open`, the in-process `dreamd mcp`) opens a
//! `TantivyIndexHandle`, extracts its
//! `mpsc::Sender<IndexerMsg>` via [`TantivyIndexHandle::sender`], and threads
//! that sender into `MemoryCoordinator::open` so each successful append can
//! `send` (awaited) an [`IndexerMsg::Append`]. The coordinator never holds the
//! `IndexWriter`; the writer lives entirely on the indexer task. This keeps
//! each actor with exactly one mutable resource.
//!
//! **Module split (BZR-170).** This file keeps the open/read handle:
//! [`TantivyIndexHandle::open`] (manifest check, coverage pass, reader), `flush`,
//! `shutdown`, and `close`. The writer-owning task and its message enum live in
//! [`crate::server::indexer_actor`]; the on-disk watermark and
//! [`assess_index_freshness`] live in [`crate::server::index_freshness`]. Both
//! are re-exported here, so `tantivy_handle::…` imports resolve too.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dreamd_protocol::EventId;
use tantivy::directory::MmapDirectory;
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument};
use tokio::sync::{mpsc, oneshot};

use crate::coordinator::LogIdentity;
use crate::index::{
    build_schema, check_manifest_version, IndexManifest, ManifestCheckOutcome,
    ManifestVersionError, INDEX_MANIFEST_FILENAME, SCHEMA_VERSION,
};
use crate::io::write_atomic;
use crate::layout::AgentRoot;
use crate::recurrence::RecallReader;
use crate::server::index_coverage::cover;
use crate::server::index_freshness::{read_jsonl_events, read_progress, CommitMark};
use crate::server::index_map::{
    io_to_index, tantivy_io_to_index, tantivy_to_index, IndexError, IndexHandle,
};
use crate::server::indexer_actor::{
    index_semantic_lessons, run_indexer, IndexerHandle, IndexerPersist, IndexerState,
    DEFAULT_INDEXER_CHANNEL_CAPACITY,
};
use crate::writer_lock::{StoreGuard, WriterLock};

// Freshness and the indexer actor live in sibling modules (BZR-170). Their
// public surface is re-exported so `crate::server::tantivy_handle::…` paths
// (including `memory_store.rs` and the `server/mod.rs` list) resolve.
pub use crate::server::index_freshness::{
    assess_index_freshness, IndexFreshness, INDEX_PROGRESS_FILENAME,
};
pub use crate::server::indexer_actor::{
    read_semantic_pass_record, IndexerMsg, SemanticPassRecord, SEMANTIC_PASS_FILENAME,
};

/// Wall-clock cadence at which the indexer commits accumulated `add_document`
/// calls to Tantivy.
///
/// Not read from config: callers pass the duration. Production callers pass
/// this value; tests pass shorter durations for observability.
pub const DEFAULT_COMMIT_CADENCE: Duration = Duration::from_secs(5);

/// Writer heap budget, identical to the WEG-24 spike measurement
/// (`tests/bin/tantivy_spike.rs::WRITER_HEAP_BYTES`). No new spike is needed
/// — do not raise without one.
pub const WRITER_HEAP_BYTES: usize = 50_000_000;

/// Relative directory holding the per-project Tantivy index segments.
pub const INDEX_DIR_NAME: &str = "index";

/// How long a recall waits for the indexer to commit the appends ahead of it
/// (BZR-1437). Past it, the recall searches the last commit.
pub(crate) const RECALL_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

/// What [`RecallFlusher::commit_pending`] did. The recall searches either way,
/// so this is a plain enum, not a `Result` a caller could `?` into a failure.
#[derive(Debug)]
pub(crate) enum RecallFlush {
    /// The index had committed every counted append; nothing was sent.
    NothingPending,
    /// The indexer committed what it held, reloaded the reader, and acked.
    Committed,
    /// The persist step failed. If Tantivy committed, the reader was reloaded.
    Failed(IndexError),
    /// The indexer task is gone: its channel is closed or the ack was dropped.
    IndexerGone,
    /// No ack within the wait, the send included.
    TimedOut,
}

/// Commits a project's pending appends before a recall (BZR-1437). Cloned out
/// of a [`TantivyIndexHandle`], so no map lock is held across the wait.
#[derive(Clone)]
pub(crate) struct RecallFlusher {
    indexer: mpsc::Sender<IndexerMsg>,
    committed: Arc<Mutex<CommitMark>>,
}

impl RecallFlusher {
    /// Commit before a recall when `appended` is more than the index has
    /// committed, waiting at most [`RECALL_FLUSH_TIMEOUT`].
    ///
    /// `appended` is `AppendMark::appended` of the coordinator that feeds this
    /// index, read before this call. The coordinator counts an append before it
    /// hands it to the indexer and acks it after, so every append acked before
    /// that read is counted. The mark's `committed_appends` grows only after a
    /// commit and its reader reload. So with nothing pending this sends nothing
    /// and returns at once, and a burst of recalls after one append commits once.
    ///
    /// Otherwise it sends one `IndexerMsg::Flush`. The indexer channel is FIFO
    /// and the coordinator awaits its `Append` send, so the flush queues behind
    /// every counted append. A timeout, a failed persist or a gone indexer is
    /// logged here; the recall then searches the last commit.
    pub(crate) async fn commit_pending(&self, appended: u64) -> RecallFlush {
        self.commit_pending_within(appended, RECALL_FLUSH_TIMEOUT)
            .await
    }

    /// [`Self::commit_pending`] with the wait as an argument, for tests.
    async fn commit_pending_within(&self, appended: u64, limit: Duration) -> RecallFlush {
        let committed = self
            .committed
            .lock()
            .expect("commit mark poisoned")
            .committed_appends;
        if committed >= appended {
            return RecallFlush::NothingPending;
        }
        let outcome = tokio::time::timeout(limit, flush_once(&self.indexer))
            .await
            .unwrap_or(RecallFlush::TimedOut);
        match &outcome {
            RecallFlush::Failed(e) => {
                tracing::warn!(error = ?e, "commit before recall failed; searching the last commit");
            }
            RecallFlush::TimedOut => {
                tracing::warn!(
                    wait = ?limit,
                    "the indexer did not commit within the recall wait; searching the last commit"
                );
            }
            RecallFlush::IndexerGone => {
                tracing::debug!("the indexer is gone; searching the last commit");
            }
            RecallFlush::NothingPending | RecallFlush::Committed => {}
        }
        outcome
    }
}

/// Send one `IndexerMsg::Flush` and wait for its ack.
async fn flush_once(indexer: &mpsc::Sender<IndexerMsg>) -> RecallFlush {
    let (ack, rx) = oneshot::channel();
    if indexer.send(IndexerMsg::Flush { ack }).await.is_err() {
        return RecallFlush::IndexerGone;
    }
    match rx.await {
        Ok(Ok(())) => RecallFlush::Committed,
        Ok(Err(e)) => RecallFlush::Failed(e),
        Err(_) => RecallFlush::IndexerGone,
    }
}

/// Tantivy-backed concrete [`IndexHandle`] for one project root.
pub struct TantivyIndexHandle {
    last_used: Mutex<Instant>,
    indexer: IndexerHandle,
    reader: RecallReader,
    /// What the indexer's persist step last published (BZR-1243).
    commit_mark: Arc<Mutex<CommitMark>>,
    /// The writer lock's guard (DRM-51), for recall's check.
    store: StoreGuard,
    #[cfg(test)]
    counts: Arc<crate::server::indexer_actor::IndexerCounts>,
}

impl TantivyIndexHandle {
    /// Open (or create) the per-project Tantivy index under
    /// `<agent_root>/.agent/.dreamd/index/`. On first open for a new project,
    /// writes `<agent_root>/.agent/.dreamd/index_manifest.json` with the
    /// binary's current `SCHEMA_VERSION`. Runs the coverage pass and the
    /// semantic pass, commits them through the persist step, then spawns the
    /// indexer task on the current tokio runtime.
    ///
    /// The ledger edges go through `lock.ledger()`.
    ///
    /// `lock` must cover `agent_root`: nothing here, including the schema
    /// wipe, runs without the project writer lock. The indexer task keeps a
    /// clone of it, so the lock outlives a handle whose task was aborted until
    /// that task, and its `IndexWriter`, are gone.
    pub fn open(
        agent_root: &AgentRoot,
        lock: &WriterLock,
        commit_cadence: Duration,
    ) -> Result<Self, IndexError> {
        if !lock.covers(agent_root) {
            return Err(IndexError::WriterLock(format!(
                "the project writer lock held by this process does not cover {}",
                agent_root.project_root().display()
            )));
        }
        let dreamd_dir = agent_root.dreamd_dir();
        std::fs::create_dir_all(&dreamd_dir).map_err(io_to_index)?;

        let index_dir = dreamd_dir.join(INDEX_DIR_NAME);
        std::fs::create_dir_all(&index_dir).map_err(io_to_index)?;

        let manifest_path = dreamd_dir.join(INDEX_MANIFEST_FILENAME);
        let progress_path = dreamd_dir.join(INDEX_PROGRESS_FILENAME);
        let jsonl_path = agent_root.episodic_jsonl();

        // Index schema bump => rebuild the derived cache from JSONL (ARCHITECTURE.md §4).
        // This is not `dreamd migrate` (ARCHITECTURE.md §7, durable data); the
        // index is a rebuildable cache.
        match check_manifest_version(&manifest_path) {
            Ok(ManifestCheckOutcome::NeedsMigration { from }) => {
                tracing::warn!(
                    from,
                    to = SCHEMA_VERSION,
                    "index schema outdated; rebuilding from JSONL"
                );
                let _ = std::fs::remove_dir_all(&index_dir);
                let _ = std::fs::remove_file(&manifest_path);
                // The wiped index holds no ids, so the coverage pass below
                // re-indexes the whole log; the watermark goes with it.
                let _ = std::fs::remove_file(&progress_path);
                std::fs::create_dir_all(&index_dir).map_err(io_to_index)?;
            }
            Err(ManifestVersionError::TooNew { manifest, binary }) => {
                return Err(IndexError::Other(format!(
                    "index schema {manifest:?} is newer than binary {binary:?}; \
                     upgrade dreamd, or wipe the index dir to rebuild under this binary"
                )));
            }
            _ => {}
        }

        let (schema, fields) = build_schema();
        let index = open_or_create_index(&index_dir, schema, &manifest_path, &progress_path)?;
        write_manifest_if_absent(&manifest_path)?;
        // Manual: the persist step reloads it right after every Tantivy commit
        // (BZR-1437), so a commit is visible the moment the step returns, with
        // no file-watch poll in between.
        let reader = RecallReader::open(&index, ReloadPolicy::Manual).map_err(tantivy_to_index)?;
        let mut writer: IndexWriter<TantivyDocument> =
            index.writer(WRITER_HEAP_BYTES).map_err(tantivy_to_index)?;

        // A Manual reader over the writer's own index: the coverage pass sees
        // exactly the last commit.
        let coverage: IndexReader = writer
            .index()
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .map_err(tantivy_to_index)?;

        // 1. The log's identity, before the read: a change after this point is
        //    either in the read or seen by the indexer's first tick.
        let log = LogIdentity::at(&jsonl_path).map_err(io_to_index)?;
        // 2. The set difference between the log and the index.
        let events = read_jsonl_events(&jsonl_path)?;
        cover(&mut writer, &fields, &coverage, &events)?;
        // 3. Fold `semantic/LESSONS.md` into the same commit (AILAB-205). One
        //    insertion point covers three recovery paths — cold start, the
        //    schema-migration rebuild above, and `dreamd doctor --repair`
        //    (which reopens through this same function).
        index_semantic_lessons(&mut writer, &fields, agent_root)?;
        // 4–5. Every log id is pending, so the commit backfills any `index_doc`
        //    edge a crash skipped, and the watermark becomes the log's largest
        //    id. Semantic lesson docs are not edges.
        let commit_mark = Arc::new(Mutex::new(CommitMark::default()));
        let mut persist = IndexerPersist::new(
            progress_path.clone(),
            lock.ledger().clone(),
            &read_progress(&progress_path)?,
            Arc::clone(&commit_mark),
        );
        persist.reload_on_commit(reader.clone());
        persist.cover_all(&events);
        persist.commit(&mut writer)?;
        // 6. The persist step reloaded the reader, but a reload error there
        //    only warns. Reload once more and fail `open` if it cannot load the
        //    commit, so recall reflects the commit the moment `open()` returns:
        //    the cross-harness read-after-open case (a fresh process indexing a
        //    prior process's append, WEG-264).
        reader.reload().map_err(tantivy_to_index)?;

        // 7. The indexer task.
        #[cfg(test)]
        let counts = Arc::clone(&persist.counts);
        let (tx, rx) = mpsc::channel::<IndexerMsg>(DEFAULT_INDEXER_CHANNEL_CAPACITY);
        let state = IndexerState {
            persist,
            coverage,
            agent_root: agent_root.clone(),
            log,
        };
        let store = lock.guard().clone();
        let lock = lock.clone();
        let join = tokio::spawn(async move {
            let _lock = lock;
            run_indexer(writer, fields, rx, commit_cadence, state).await
        });

        Ok(Self {
            last_used: Mutex::new(Instant::now()),
            indexer: IndexerHandle { tx, join },
            reader,
            commit_mark,
            store,
            #[cfg(test)]
            counts,
        })
    }

    /// What the indexer was asked to commit and committed (BZR-1437).
    #[cfg(test)]
    pub(crate) fn counts(&self) -> &crate::server::indexer_actor::IndexerCounts {
        &self.counts
    }

    /// What the indexer has committed, as of its last successful persist step
    /// (BZR-1243). After `open` it holds open's watermark and 0.
    pub fn commit_mark(&self) -> CommitMark {
        self.commit_mark
            .lock()
            .expect("commit mark poisoned")
            .clone()
    }

    /// Clone the sender for the indexer task. Pass into
    /// `MemoryCoordinator::open` so coordinator appends route to this index.
    pub fn sender(&self) -> mpsc::Sender<IndexerMsg> {
        self.indexer.sender()
    }

    /// What a recall uses to commit the appends ahead of it (BZR-1437).
    pub(crate) fn recall_flusher(&self) -> RecallFlusher {
        RecallFlusher {
            indexer: self.sender(),
            committed: Arc::clone(&self.commit_mark),
        }
    }

    /// DRM-51: `Err` once the store was replaced under the writer lock this
    /// index was opened with. A recall checks it before it searches, because
    /// the index at the path may now be another writer's.
    pub fn check_store(&self) -> Result<(), IndexError> {
        Ok(self.store.check()?)
    }

    /// Has a check, by this handle or by any writer sharing its writer lock,
    /// found the store replaced? Reads the guard's flag only; no `stat`
    /// (DRM-95).
    pub fn store_replaced(&self) -> bool {
        self.store.is_replaced()
    }

    /// Returns this project's reader, with the recurrence warmer attached
    /// (BZR-1242). Used by HTTP handlers to execute recall queries (WEG-69).
    pub fn reader(&self) -> &RecallReader {
        &self.reader
    }

    /// Update `last_used` to `Instant::now()`. The in-process MCP store calls
    /// it after each recall through its `ProjectIndexMap::get_or_open`.
    pub fn touch(&self) {
        *self.last_used.lock().expect("last_used mutex poisoned") = Instant::now();
    }

    /// Remove decayed event IDs from the Tantivy index (WEG-62).
    /// Called by the dream cycle orchestrator after the cycle's plan
    /// (`plan_cycle`) has committed the log rewrite.
    /// No-op if `event_ids` is empty (still sends message to stay on the indexer task).
    pub async fn prune_decayed_events(&self, event_ids: Vec<EventId>) -> Result<(), IndexError> {
        let (tx, rx) = oneshot::channel();
        self.indexer
            .sender()
            .send(IndexerMsg::PruneDecayedEvents {
                event_ids,
                response: tx,
            })
            .await
            .map_err(|_| IndexError::ChannelClosed)?;
        rx.await.map_err(|_| IndexError::TaskDropped)?
    }

    /// Re-index `<agent_root>/.agent/semantic/LESSONS.md` as `layer=semantic`
    /// documents (AILAB-205). Called by the dream cycle after
    /// consolidation rewrites the file so a live daemon serves the new lessons
    /// without a restart.
    ///
    /// Idempotent: the pass deletes every semantic document and re-adds the
    /// file's current lesson set, so running it twice is indistinguishable from
    /// running it once. A missing LESSONS.md is a silent no-op.
    pub async fn index_semantic_lessons(&self, agent_root: AgentRoot) -> Result<(), IndexError> {
        let (tx, rx) = oneshot::channel();
        self.indexer
            .sender()
            .send(IndexerMsg::IndexSemanticLessons {
                agent_root,
                response: tx,
            })
            .await
            .map_err(|_| IndexError::ChannelClosed)?;
        rx.await.map_err(|_| IndexError::TaskDropped)?
    }

    /// Force a Tantivy commit + progress-file update and wait for it.
    ///
    /// The shutdown drain's fallback (AILAB-162): `run_watch`'s drain prefers
    /// [`Self::shutdown`], but that consumes `self` and
    /// the primary handle is an `Arc` shared with `AppState`. When
    /// `Arc::try_unwrap` cannot recover sole ownership, this is the drain — it
    /// rides the existing [`IndexerMsg::Flush`] path, so there is exactly one
    /// commit implementation (the indexer's persist step) and no second,
    /// shutdown-only code path that could drift from it.
    ///
    /// Unlike `shutdown` it leaves the indexer task running. That is the point:
    /// a shared handle has other owners, and the process is about to exit
    /// anyway — what must not be lost is the batch already accumulated in the
    /// writer, which this commits.
    pub(crate) async fn flush(&self) -> Result<(), IndexError> {
        let (tx, rx) = oneshot::channel();
        self.sender()
            .send(IndexerMsg::Flush { ack: tx })
            .await
            .map_err(|_| IndexError::ChannelClosed)?;
        rx.await.map_err(|_| IndexError::TaskDropped)?
    }

    /// Run the coverage pass on the live indexer and wait for its report.
    #[cfg(test)]
    pub(crate) async fn resync(
        &self,
    ) -> Result<crate::server::index_coverage::CoverageReport, IndexError> {
        let (tx, rx) = oneshot::channel();
        self.sender()
            .send(IndexerMsg::Resync { ack: Some(tx) })
            .await
            .map_err(|_| IndexError::ChannelClosed)?;
        rx.await.map_err(|_| IndexError::TaskDropped)?
    }

    /// Async drain path. Drops the indexer sender, awaits task completion
    /// (which performs a final commit before exiting). Preferred over
    /// [`IndexHandle::close`] when called from an async context — sidesteps
    /// the sync/async runtime juggling in `close`.
    pub async fn shutdown(self) -> Result<(), IndexError> {
        let IndexerHandle { tx, join } = self.indexer;
        drop(tx);
        join.await
            .map_err(|e| IndexError::Other(format!("indexer task join: {e}")))?;
        Ok(())
    }
}

impl IndexHandle for TantivyIndexHandle {
    /// Sync close path for [`crate::server::ProjectIndexMap`] eviction.
    ///
    /// When invoked from outside a tokio runtime (typical `Drop` /
    /// map-eviction timing), `close` builds a fresh current-thread
    /// runtime and drains the indexer task — that path produces the same
    /// final commit as [`Self::shutdown`].
    ///
    /// When invoked from inside a runtime, `close` cannot safely block on
    /// the indexer's `JoinHandle`: this crate's tokio features (see
    /// `crates/dreamd-core/Cargo.toml`) deliberately exclude `rt-multi-thread`,
    /// so `tokio::task::block_in_place` is unavailable.
    /// In that case `close` drops the sender and `abort`s the task —
    /// the in-flight batch is lost. Async callers should prefer
    /// [`Self::shutdown`] for guaranteed drain.
    fn close(self) -> Result<(), IndexError> {
        let IndexerHandle { tx, join } = self.indexer;
        drop(tx);
        match tokio::runtime::Handle::try_current() {
            Ok(_) => {
                join.abort();
            }
            Err(_) => {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| IndexError::Other(format!("build runtime for close: {e}")))?;
                rt.block_on(async move {
                    let _ = join.await;
                });
            }
        }
        Ok(())
    }

    fn last_used(&self) -> Instant {
        *self.last_used.lock().expect("last_used mutex poisoned")
    }
}

// ── Manifest persistence ─────────────────────────────────────────────────────

fn write_manifest_if_absent(path: &Path) -> Result<(), IndexError> {
    if path.exists() {
        return Ok(());
    }
    let manifest = IndexManifest::current();
    let bytes = serde_json::to_vec(&manifest)
        .map_err(|e| IndexError::Other(format!("serialize {INDEX_MANIFEST_FILENAME}: {e}")))?;
    write_atomic(path, &bytes)
        .map_err(|e| IndexError::Other(format!("write {INDEX_MANIFEST_FILENAME}: {e}")))?;
    Ok(())
}

/// Open or create the on-disk Tantivy index. If the directory holds a stale
/// schema with no manifest (or a mismatch open_or_create cannot reconcile),
/// wipe the index cache once and retry — the same coverage pass then rebuilds
/// it from the JSONL, as in the manifest-driven self-heal, not `dreamd migrate`.
fn open_or_create_index(
    index_dir: &Path,
    schema: tantivy::schema::Schema,
    manifest_path: &Path,
    progress_path: &Path,
) -> Result<Index, IndexError> {
    match try_open_or_create(index_dir, schema.clone()) {
        Ok(index) => Ok(index),
        Err(e) if is_schema_incompatible(&e) => {
            tracing::warn!(
                error = %e,
                "index schema incompatible with binary; rebuilding from JSONL"
            );
            let _ = std::fs::remove_dir_all(index_dir);
            let _ = std::fs::remove_file(manifest_path);
            let _ = std::fs::remove_file(progress_path);
            std::fs::create_dir_all(index_dir).map_err(io_to_index)?;
            try_open_or_create(index_dir, schema)
        }
        Err(e) => Err(e),
    }
}

fn try_open_or_create(
    index_dir: &Path,
    schema: tantivy::schema::Schema,
) -> Result<Index, IndexError> {
    let mmap_dir = MmapDirectory::open(index_dir).map_err(tantivy_io_to_index)?;
    Index::open_or_create(mmap_dir, schema).map_err(tantivy_to_index)
}

/// Does this open failure mean the on-disk index was written under a different
/// schema and must be rebuilt? Gates a `remove_dir_all`, so it is narrowed
/// to one variant: [`IndexError::SchemaIncompatible`], which only
/// `tantivy_to_index` mints, and only from `TantivyError::SchemaError`
/// (BZR-170). No rendered string is searched. That keeps
/// `tantivy_io_to_index`'s [`IndexError::TantivyDirectory`] out — its payload
/// embeds the *directory path*, so a store living under a path containing
/// "schema" must never wipe — and keeps any other [`IndexError::Tantivy`]
/// payload out even when it happens to mention a schema.
///
/// Deliberately does not try to catch `TantivyError::IncompatibleIndex` (a
/// tantivy index-*format* mismatch). That variant renders through
/// `Incompatibility`'s hand-written `Debug`, which emits `"Library version: N,
/// index version: M. …"` — containing neither "incompatible" nor "schema", so
/// a string match on "incompatible" would never catch it and would only widen
/// the false-positive surface. A format mismatch stays a loud startup error,
/// not a silent wipe.
fn is_schema_incompatible(err: &IndexError) -> bool {
    matches!(err, IndexError::SchemaIncompatible(_))
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    // Read only by the `#[cfg(unix)]` coordinator↔indexer tests below, so the
    // import carries the same gate and does not go unused off Unix. Those
    // tests say per test whether their gate is still needed.
    #[cfg(unix)]
    use crate::coordinator::{MemoryCoordinator, MemoryCoordinatorMsg};
    use crate::index::{Layer, SchemaFields};
    use crate::server::index_freshness::{write_progress, IndexProgress};
    use crate::server::index_map::{ProjectIndexMap, ProjectIndexMapConfig};
    use crate::server::indexer_actor::{
        add_document, semantic_event_id, write_semantic_pass_record, SemanticPassOutcome,
    };
    use crate::test_support::{unique_tmpdir, DirGuard};
    use crate::writer_lock::WriterKind;
    use chrono::{DateTime, Utc};
    use dreamd_protocol::AgentLearning;
    use std::io::Write;
    use std::path::PathBuf;
    use tantivy::query::AllQuery;
    use tantivy::ReloadPolicy;

    const SAMPLE_ULID_BASE: &str = "01ARZ3NDEKTSV4RRFFQ69G5FA";

    /// One project writer token per root per test; every open and start on
    /// that root in the test borrows it.
    fn writer_lock(agent_root: &AgentRoot) -> WriterLock {
        WriterLock::acquire(agent_root, WriterKind::Watch).expect("project writer lock")
    }

    fn make_event_id(suffix_char: char) -> EventId {
        // 26-char Crockford ULID, last char varies for ordering tests.
        let raw = format!("evt_{SAMPLE_ULID_BASE}{suffix_char}");
        EventId::parse(&raw).expect("synthesize EventId")
    }

    /// Build a minimal `AgentLearning` with `pain=5, importance=6, pinned=false`.
    /// Fixed neutral values make test score assertions predictable without
    /// coupling tests to the salience formula constants.
    fn sample_learning(id: EventId, skill: &str, content: &str) -> AgentLearning {
        AgentLearning {
            x_source: None,
            schema_version: "1.0.0".to_string(),
            id,
            timestamp: DateTime::parse_from_rfc3339("2026-05-14T08:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            pain: 5.0,
            importance: 6.0,
            pinned: false,
            skill_action: skill.to_string(),
            source_harness: "test-harness".to_string(),
            content: content.to_string(),
        }
    }

    fn prime_jsonl(dir: &Path, learnings: &[AgentLearning]) -> PathBuf {
        let agent_root = AgentRoot::new(dir);
        let path = agent_root.episodic_jsonl();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut bytes = Vec::new();
        for l in learnings {
            let mut line = serde_json::to_string(l).unwrap();
            line.push('\n');
            bytes.extend_from_slice(line.as_bytes());
        }
        std::fs::write(&path, &bytes).unwrap();
        path
    }

    /// Open a fresh reader at the on-disk index dir and read every alive
    /// document's recall recurrence from its table (BZR-1242). Returns one
    /// `u64` per alive document, in segment order.
    fn read_recurrence_values(agent_root: &AgentRoot) -> Vec<u64> {
        let index_dir = agent_root.dreamd_dir().join(INDEX_DIR_NAME);
        let index = Index::open_in_dir(&index_dir).expect("open index for read");
        let reader = RecallReader::open(&index, ReloadPolicy::Manual).expect("reader");
        reader.reload().expect("reload reader");
        let searcher = reader.searcher();
        let tables = reader.recurrence(&searcher).expect("recurrence tables");
        let mut out = Vec::new();
        for segment_reader in searcher.segment_readers() {
            let table = tables
                .segment(segment_reader.segment_id())
                .expect("a table for every segment");
            for doc_id in segment_reader.doc_ids_alive() {
                out.push(u64::from(table.get(doc_id)));
            }
        }
        out
    }

    fn count_docs(agent_root: &AgentRoot) -> usize {
        let index_dir = agent_root.dreamd_dir().join(INDEX_DIR_NAME);
        let index = Index::open_in_dir(&index_dir).expect("open index for count");
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .expect("reader builder");
        reader.reload().expect("reload reader");
        let searcher = reader.searcher();
        searcher
            .search(&AllQuery, &tantivy::collector::Count)
            .expect("count")
    }

    async fn flush(handle: &TantivyIndexHandle) -> Result<(), IndexError> {
        // Delegates to the `pub(crate)` method (AILAB-162) so tests and the
        // shutdown drain exercise the same flush path.
        handle.flush().await
    }

    #[tokio::test]
    async fn lock_files_present_post_sigkill_do_not_block_open() {
        let dir = unique_tmpdir("locks");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let index_dir = agent_root.dreamd_dir().join(INDEX_DIR_NAME);
        std::fs::create_dir_all(&index_dir).unwrap();
        // Prime the directory with plain (non-flocked) lock-named files.
        std::fs::write(index_dir.join(".tantivy-writer.lock"), b"").unwrap();
        std::fs::write(index_dir.join(".tantivy-meta.lock"), b"").unwrap();

        let lock = writer_lock(&agent_root);
        let handle = TantivyIndexHandle::open(&agent_root, &lock, DEFAULT_COMMIT_CADENCE)
            .expect("open succeeds despite leftover lock files");
        handle.shutdown().await.expect("shutdown");

        // Open did not unlink the files.
        assert!(index_dir.join(".tantivy-writer.lock").exists());
        assert!(index_dir.join(".tantivy-meta.lock").exists());
    }

    // Recurrence after open; the coverage pass ignores the watermark (BZR-1236).

    #[tokio::test]
    async fn open_assigns_final_cluster_count() {
        let dir = unique_tmpdir("replay-cluster");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);

        // 3 rust.test events interleaved with 1 python.pytest event.
        let learnings = vec![
            sample_learning(make_event_id('0'), "rust.test", "first rust"),
            sample_learning(make_event_id('1'), "python.pytest", "py one"),
            sample_learning(make_event_id('2'), "rust.test", "second rust"),
            sample_learning(make_event_id('3'), "rust.test", "third rust"),
        ];
        prime_jsonl(&dir, &learnings);

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, DEFAULT_COMMIT_CADENCE).expect("open");
        handle.shutdown().await.expect("shutdown");

        let values = read_recurrence_values(&agent_root);
        assert_eq!(values.len(), 4, "all four events indexed");
        // Three values are 3 (the rust.test cluster), one is 1 (python.pytest).
        let threes = values.iter().filter(|&&v| v == 3).count();
        let ones = values.iter().filter(|&&v| v == 1).count();
        assert_eq!(threes, 3, "rust cluster docs each carry final count 3");
        assert_eq!(ones, 1, "lone python.pytest doc carries count 1");
    }

    /// An event at or below the watermark is still indexed: an event merged in
    /// below the newest indexed id must not be skipped (BZR-1236).
    #[tokio::test]
    async fn open_indexes_events_at_or_below_the_watermark() {
        let dir = unique_tmpdir("open-watermark");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);

        let id_a = make_event_id('A');
        let id_b = make_event_id('B');
        let id_c = make_event_id('C');
        let learnings = vec![
            sample_learning(id_a.clone(), "rust.test", "alpha"),
            sample_learning(id_b.clone(), "rust.test", "beta"),
            sample_learning(id_c.clone(), "rust.test", "gamma"),
        ];
        prime_jsonl(&dir, &learnings);

        // Pre-seed the watermark at B. The coverage pass does not read it.
        let dreamd_dir = agent_root.dreamd_dir();
        std::fs::create_dir_all(&dreamd_dir).unwrap();
        let progress = IndexProgress {
            last_indexed_id: Some(id_b.as_str().to_owned()),
        };
        write_progress(&dreamd_dir.join(INDEX_PROGRESS_FILENAME), &progress).unwrap();

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, DEFAULT_COMMIT_CADENCE).expect("open");
        handle.shutdown().await.expect("shutdown");

        let values = read_recurrence_values(&agent_root);
        // All three events are indexed, each with its cluster's all-time
        // count over the whole JSONL.
        assert_eq!(values, vec![3, 3, 3]);
    }

    // Steady-state recurrence is the all-time count (BZR-1242).

    #[tokio::test]
    async fn live_appends_carry_the_all_time_count() {
        let dir = unique_tmpdir("steady-counter");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        // No JSONL primed — start clean.
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60)).expect("open");
        let tx = handle.sender();

        for c in ['0', '1', '2'] {
            let id = make_event_id(c);
            let learning = sample_learning(id.clone(), "rust.test", "body");
            tx.send(IndexerMsg::Append {
                event_id: id,
                learning,
            })
            .await
            .expect("send append");
        }
        flush(&handle).await.expect("flush ok");
        drop(tx);
        handle.shutdown().await.expect("shutdown");

        let values = read_recurrence_values(&agent_root);
        let mut sorted = values.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            vec![3, 3, 3],
            "steady-state appends carry the all-time count"
        );
    }

    #[tokio::test]
    async fn an_older_doc_sees_a_later_append_in_its_cluster() {
        let dir = unique_tmpdir("staleness");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60)).expect("open");
        let tx = handle.sender();

        // First append: the cluster holds one doc.
        let id1 = make_event_id('A');
        tx.send(IndexerMsg::Append {
            event_id: id1.clone(),
            learning: sample_learning(id1, "rust.test", "first"),
        })
        .await
        .unwrap();
        flush(&handle).await.expect("flush 1");

        // Second append: both docs read the cluster's count, 2. The first doc
        // is not rewritten; its count is derived.
        let id2 = make_event_id('B');
        tx.send(IndexerMsg::Append {
            event_id: id2.clone(),
            learning: sample_learning(id2, "rust.test", "second"),
        })
        .await
        .unwrap();
        flush(&handle).await.expect("flush 2");
        drop(tx);
        handle.shutdown().await.expect("shutdown");

        let mut values = read_recurrence_values(&agent_root);
        values.sort_unstable();
        assert_eq!(
            values,
            vec![2, 2],
            "an older doc reads the cluster's count after a later append"
        );
    }

    #[tokio::test]
    async fn progress_file_written_after_commit_only() {
        let dir = unique_tmpdir("progress-after");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let progress_path = agent_root.dreamd_dir().join(INDEX_PROGRESS_FILENAME);

        // Long cadence so the cadence ticker won't fire during the test.
        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60)).expect("open");
        // Empty JSONL: open commits, but the watermark is still none, so the
        // persist step writes no progress file yet.
        assert!(
            !progress_path.exists(),
            "no progress file before any commit"
        );

        let id = make_event_id('0');
        handle
            .sender()
            .send(IndexerMsg::Append {
                event_id: id.clone(),
                learning: sample_learning(id, "rust.test", "x"),
            })
            .await
            .unwrap();
        // Still no commit — the file should not exist yet.
        assert!(
            !progress_path.exists(),
            "no progress file before flush/commit"
        );

        flush(&handle).await.expect("flush");
        assert!(
            progress_path.exists(),
            "progress file appears after successful commit"
        );

        handle.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn progress_file_records_last_indexed_id() {
        let dir = unique_tmpdir("progress-record");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60)).expect("open");
        let id = make_event_id('Z');
        handle
            .sender()
            .send(IndexerMsg::Append {
                event_id: id.clone(),
                learning: sample_learning(id.clone(), "rust.test", "body"),
            })
            .await
            .unwrap();
        flush(&handle).await.expect("flush");
        handle.shutdown().await.expect("shutdown");

        let bytes = std::fs::read(agent_root.dreamd_dir().join(INDEX_PROGRESS_FILENAME))
            .expect("progress file");
        let progress: IndexProgress = serde_json::from_slice(&bytes).expect("parse");
        assert_eq!(progress.last_indexed_id.as_deref(), Some(id.as_str()));
    }

    #[tokio::test]
    async fn manifest_written_on_first_open_only() {
        let dir = unique_tmpdir("manifest-once");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();
        let manifest_path = agent_root.dreamd_dir().join(INDEX_MANIFEST_FILENAME);

        let lock = writer_lock(&agent_root);
        let h1 = TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60))
            .expect("first open");
        h1.shutdown().await.expect("shutdown 1");
        let mtime1 = std::fs::metadata(&manifest_path)
            .expect("manifest present after first open")
            .modified()
            .expect("modified time");

        // Sleep enough that any rewrite would have a distinguishably-newer mtime.
        std::thread::sleep(Duration::from_millis(50));
        let h2 = TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60))
            .expect("second open");
        h2.shutdown().await.expect("shutdown 2");
        let mtime2 = std::fs::metadata(&manifest_path)
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(mtime1, mtime2, "manifest must not be rewritten on re-open");
    }

    #[tokio::test]
    async fn commit_cadence_constructor_arg_drives_tick() {
        let dir = unique_tmpdir("cadence");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();
        let progress_path = agent_root.dreamd_dir().join(INDEX_PROGRESS_FILENAME);

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_millis(50)).expect("open");
        let id = make_event_id('Q');
        handle
            .sender()
            .send(IndexerMsg::Append {
                event_id: id.clone(),
                learning: sample_learning(id, "rust.test", "tick"),
            })
            .await
            .unwrap();

        // Wait until the cadence tick fires and the progress file appears.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if progress_path.exists() {
                break;
            }
            if Instant::now() >= deadline {
                panic!("cadence tick did not produce a commit within 5s");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        handle.shutdown().await.expect("shutdown");
    }

    // Open skips mid-file blank and corrupt lines (SPEC.md "Corrupt input",
    // WEG-427).

    #[tokio::test]
    async fn replay_skips_blank_midfile_line_in_jsonl() {
        let dir = unique_tmpdir("replay-blank");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let jsonl_path = agent_root.episodic_jsonl();
        std::fs::create_dir_all(jsonl_path.parent().unwrap()).unwrap();

        let good1 = sample_learning(make_event_id('0'), "rust.test", "first");
        let good2 = sample_learning(make_event_id('1'), "rust.test", "after blank");
        let mut bytes = serde_json::to_string(&good1).unwrap();
        bytes.push('\n');
        bytes.push('\n'); // mid-file blank — skipped
        let mut tail = serde_json::to_string(&good2).unwrap();
        tail.push('\n');
        bytes.push_str(&tail);
        std::fs::write(&jsonl_path, bytes.as_bytes()).unwrap();

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60)).expect("open");
        handle.shutdown().await.expect("shutdown");

        assert_eq!(
            count_docs(&agent_root),
            2,
            "both valid records indexed; mid-file blank skipped"
        );
    }

    #[tokio::test]
    async fn replay_skips_unparseable_midfile_record() {
        let dir = unique_tmpdir("replay-bad");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let jsonl_path = agent_root.episodic_jsonl();
        std::fs::create_dir_all(jsonl_path.parent().unwrap()).unwrap();

        let good1 = sample_learning(make_event_id('0'), "rust.test", "first");
        let mut bytes = serde_json::to_string(&good1).unwrap();
        bytes.push('\n');
        bytes.push_str("{not json}\n"); // unparseable mid-file — skipped
        let good2 = sample_learning(make_event_id('1'), "rust.test", "after bad");
        bytes.push_str(&serde_json::to_string(&good2).unwrap());
        bytes.push('\n');
        std::fs::write(&jsonl_path, bytes.as_bytes()).unwrap();

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60)).expect("open");
        handle.shutdown().await.expect("shutdown");

        assert_eq!(
            count_docs(&agent_root),
            2,
            "both valid records indexed; mid-file corrupt line skipped"
        );
    }

    // The `unix` gate is no longer needed: `MemoryCoordinator::open_at`'s
    // `indexer_tx` parameter is not `#[cfg(unix)]`, and nothing here is
    // Unix-only. It can be removed once this test passes on Windows.
    #[cfg(unix)]
    #[tokio::test]
    async fn coordinator_routes_appends_to_indexer_sender() {
        let dir = unique_tmpdir("coord-routes");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let (idx_tx, mut idx_rx) = mpsc::channel::<IndexerMsg>(8);
        let (coord_tx, coord_rx) = mpsc::channel::<MemoryCoordinatorMsg>(8);
        let coord = MemoryCoordinator::open_at(
            &agent_root.episodic_jsonl(),
            agent_root.project_root(),
            coord_rx,
            Some(idx_tx),
        )
        .expect("open coord");
        let coord_handle = tokio::spawn(coord.run());

        let (resp_tx, resp_rx) = oneshot::channel();
        coord_tx
            .send(MemoryCoordinatorMsg::AppendLearning {
                evidence: crate::labels::AppendEvidence::in_process(),
                learning: sample_learning(make_event_id('0'), "rust.test", "routed"),
                client_dedup_key: None,
                response_tx: resp_tx,
            })
            .await
            .expect("send append");
        let _ = resp_rx.await.expect("recv").expect("append ok");

        // Exactly one IndexerMsg::Append should have been delivered.
        let msg = tokio::time::timeout(Duration::from_secs(2), idx_rx.recv())
            .await
            .expect("indexer msg in time")
            .expect("some msg");
        match msg {
            IndexerMsg::Append { .. } => {}
            _ => panic!("expected Append"),
        }

        // Cleanly shut down the coordinator.
        let (sh_tx, sh_rx) = oneshot::channel();
        coord_tx
            .send(MemoryCoordinatorMsg::Shutdown { response_tx: sh_tx })
            .await
            .unwrap();
        sh_rx.await.unwrap();
        coord_handle.await.unwrap();
    }

    /// A full indexer channel must **block** the coordinator, not shed the message.
    ///
    /// A shed event would stay out of recall until the next coverage pass (the
    /// next open, or a resync), while later events answer queries.
    ///
    /// The setup makes the backpressure deterministic without a sleep. The
    /// consumer is gated shut, so the capacity-1 indexer channel stays full. The
    /// coordinator inbox is *also* capacity 1, but be precise about what that
    /// buys: the inbox permit is released at the coordinator's `recv`, strictly
    /// *before* `route_to_indexer` runs, so `coord_tx.send(second)` returning
    /// proves only that the first message was dequeued. On the current-thread
    /// runtime `#[tokio::test]` provides, the coordinator then runs on to its
    /// first await — the indexer `send`, which has no room — before this task is
    /// polled again; under `flavor = "multi_thread"` that last step would be a
    /// race. The count assertion, not the timing, is what makes the test sound:
    /// opening the gate must let both appends through, for three
    /// `IndexerMsg::Append`s total (the filler plus both appends). A
    /// drop-on-`Full` regression loses one or both and fails the count.
    ///
    /// The `unix` gate is no longer needed: `MemoryCoordinator::open_at`'s
    /// `indexer_tx` parameter is not `#[cfg(unix)]`, and nothing here is
    /// Unix-only. It can be removed once this test passes on Windows.
    #[cfg(unix)]
    #[tokio::test]
    async fn coordinator_blocks_then_delivers_when_indexer_channel_full() {
        let dir = unique_tmpdir("coord-full");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        // Capacity 1, pre-filled: the coordinator's next `send` finds it full.
        let (idx_tx, mut idx_rx) = mpsc::channel::<IndexerMsg>(1);
        idx_tx
            .send(IndexerMsg::Append {
                event_id: make_event_id('Z'),
                learning: sample_learning(make_event_id('Z'), "rust.test", "filler"),
            })
            .await
            .unwrap();

        // Consumer, held shut by `gate_rx`. Every message it eventually sees is
        // relayed onto `seen_rx` — the relay is roomier than the traffic, so the
        // consumer itself never blocks. Holding an undrained receiver here
        // instead would deadlock the coordinator, which is exactly the point.
        let (gate_tx, gate_rx) = oneshot::channel::<()>();
        let (seen_tx, mut seen_rx) = mpsc::channel::<IndexerMsg>(16);
        let consumer = tokio::spawn(async move {
            let _ = gate_rx.await;
            while let Some(msg) = idx_rx.recv().await {
                if seen_tx.send(msg).await.is_err() {
                    break;
                }
            }
        });

        // Capacity 1 so the second `send` below proves the coordinator is parked.
        let (coord_tx, coord_rx) = mpsc::channel::<MemoryCoordinatorMsg>(1);
        let coord = MemoryCoordinator::open_at(
            &agent_root.episodic_jsonl(),
            agent_root.project_root(),
            coord_rx,
            Some(idx_tx),
        )
        .expect("open coord");
        let coord_handle = tokio::spawn(coord.run());

        let (r1_tx, r1_rx) = oneshot::channel();
        coord_tx
            .send(MemoryCoordinatorMsg::AppendLearning {
                evidence: crate::labels::AppendEvidence::in_process(),
                learning: sample_learning(
                    make_event_id('0'),
                    "rust.test",
                    "first through a full channel",
                ),
                client_dedup_key: None,
                response_tx: r1_tx,
            })
            .await
            .expect("send first append");

        // Returns once the coordinator has dequeued the first message (the inbox
        // permit frees at `recv`); on this current-thread runtime it then runs on
        // into the parked `route_to_indexer` send before this task is polled again.
        let (r2_tx, r2_rx) = oneshot::channel();
        coord_tx
            .send(MemoryCoordinatorMsg::AppendLearning {
                evidence: crate::labels::AppendEvidence::in_process(),
                learning: sample_learning(
                    make_event_id('1'),
                    "rust.test",
                    "second through a full channel",
                ),
                client_dedup_key: None,
                response_tx: r2_tx,
            })
            .await
            .expect("send second append");

        // Release the consumer; the parked send can now make progress.
        gate_tx.send(()).expect("open consumer gate");

        // 5s bounds turn a backpressure regression that deadlocks into a fast
        // failure instead of a hung suite.
        let first = tokio::time::timeout(Duration::from_secs(5), r1_rx)
            .await
            .expect("first append must not hang behind a full indexer channel")
            .expect("recv first resp")
            .expect("first append ok");
        let second = tokio::time::timeout(Duration::from_secs(5), r2_rx)
            .await
            .expect("second append must not hang behind a full indexer channel")
            .expect("recv second resp")
            .expect("second append ok");

        let (sh_tx, sh_rx) = oneshot::channel();
        coord_tx
            .send(MemoryCoordinatorMsg::Shutdown { response_tx: sh_tx })
            .await
            .unwrap();
        sh_rx.await.unwrap();
        coord_handle.await.unwrap();
        // Coordinator dropped => its `idx_tx` clone dropped => consumer exits.
        consumer.await.expect("consumer joined");

        let mut appends = 0usize;
        while let Some(msg) = seen_rx.recv().await {
            match msg {
                IndexerMsg::Append { .. } => appends += 1,
                _ => panic!("coordinator must emit only IndexerMsg::Append"),
            }
        }
        assert_eq!(
            appends, 3,
            "1 pre-filled filler + 2 coordinator appends must all be delivered; \
             a full channel backpressures the coordinator, it never sheds"
        );

        // Both appends are durable on disk, not just in the indexer channel.
        let raw = std::fs::read_to_string(agent_root.episodic_jsonl()).expect("read jsonl");
        let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 2, "both appends must be durable in the JSONL");
        assert!(
            raw.contains(first.id.as_str()),
            "first minted id missing from JSONL"
        );
        assert!(
            raw.contains(second.id.as_str()),
            "second minted id missing from JSONL"
        );
    }

    // The `unix` gate is no longer needed: `MemoryCoordinator::open_at`'s
    // `indexer_tx` parameter is not `#[cfg(unix)]`, and nothing here is
    // Unix-only. It can be removed once this test passes on Windows.
    #[cfg(unix)]
    #[tokio::test]
    async fn idempotency_hit_does_not_emit_indexer_append() {
        let dir = unique_tmpdir("coord-dedup");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let (idx_tx, mut idx_rx) = mpsc::channel::<IndexerMsg>(8);
        let (coord_tx, coord_rx) = mpsc::channel::<MemoryCoordinatorMsg>(8);
        let coord = MemoryCoordinator::open_at(
            &agent_root.episodic_jsonl(),
            agent_root.project_root(),
            coord_rx,
            Some(idx_tx),
        )
        .expect("open coord");
        let coord_handle = tokio::spawn(coord.run());

        // First append with a dedup key.
        let dedup = Some("req-1".to_string());
        let (r1_tx, r1_rx) = oneshot::channel();
        coord_tx
            .send(MemoryCoordinatorMsg::AppendLearning {
                evidence: crate::labels::AppendEvidence::in_process(),
                learning: sample_learning(make_event_id('0'), "rust.test", "first"),
                client_dedup_key: dedup.clone(),
                response_tx: r1_tx,
            })
            .await
            .unwrap();
        let id1 = r1_rx.await.unwrap().unwrap().id;

        // Second append with the same key and the same learning — idempotency hit, no new write.
        let (r2_tx, r2_rx) = oneshot::channel();
        coord_tx
            .send(MemoryCoordinatorMsg::AppendLearning {
                evidence: crate::labels::AppendEvidence::in_process(),
                learning: sample_learning(make_event_id('1'), "rust.test", "first"),
                client_dedup_key: dedup,
                response_tx: r2_tx,
            })
            .await
            .unwrap();
        let id2 = r2_rx.await.unwrap().unwrap().id;
        assert_eq!(id1, id2, "dedup hit returns cached id");

        // Drain indexer rx and assert exactly one IndexerMsg::Append.
        let first = tokio::time::timeout(Duration::from_secs(2), idx_rx.recv())
            .await
            .expect("first msg in time")
            .expect("some msg");
        assert!(matches!(first, IndexerMsg::Append { .. }));
        let none = tokio::time::timeout(Duration::from_millis(200), idx_rx.recv()).await;
        assert!(
            none.is_err(),
            "no second IndexerMsg should be emitted on dedup hit"
        );

        let (sh_tx, sh_rx) = oneshot::channel();
        coord_tx
            .send(MemoryCoordinatorMsg::Shutdown { response_tx: sh_tx })
            .await
            .unwrap();
        sh_rx.await.unwrap();
        coord_handle.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_flushes_final_batch_to_disk() {
        let dir = unique_tmpdir("shutdown-flush");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        // 60s cadence — only the shutdown-drain path can produce the commit.
        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60)).expect("open");
        let tx = handle.sender();
        for c in ['0', '1', '2'] {
            let id = make_event_id(c);
            tx.send(IndexerMsg::Append {
                event_id: id.clone(),
                learning: sample_learning(id, "rust.test", "body"),
            })
            .await
            .unwrap();
        }
        drop(tx);
        handle.shutdown().await.expect("shutdown");

        assert_eq!(
            count_docs(&agent_root),
            3,
            "drained appends must land on disk before indexer task exits"
        );
    }

    #[tokio::test]
    async fn tantivy_handle_reader_is_accessible() {
        let dir = unique_tmpdir("reader-access");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let lock = writer_lock(&agent_root);
        let handle = TantivyIndexHandle::open(&agent_root, &lock, DEFAULT_COMMIT_CADENCE)
            .expect("open handle");
        // Confirm reader() returns without panic and produces a usable searcher.
        let _searcher = handle.reader().searcher();
        handle.shutdown().await.expect("shutdown");
    }

    /// A process that opens a `TantivyIndexHandle` and is the first to index a
    /// JSONL record must see that record on its *first* query through
    /// `reader()` (WEG-264). The reader is created before the open's commit
    /// with `ReloadPolicy::Manual`, so without a reload in `open` that commit
    /// stays invisible until a later one. This is the cross-harness case where
    /// agent #2 is the first process to index agent #1's append.
    #[tokio::test]
    async fn fresh_handle_reader_sees_replayed_events_without_reload() {
        let dir = unique_tmpdir("fresh-reader-replay");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);

        // Simulate a prior process's durable append already on disk.
        prime_jsonl(
            &dir,
            &[sample_learning(
                make_event_id('0'),
                "rust.build.zlorp-aarch64",
                "pass --features ring-prebuilt on aarch64",
            )],
        );

        // A *new* process opens the handle and queries immediately — no
        // explicit flush, no manual reader.reload().
        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, DEFAULT_COMMIT_CADENCE).expect("open");
        let count = handle
            .reader()
            .searcher()
            .search(&AllQuery, &tantivy::collector::Count)
            .expect("count");
        assert_eq!(
            count, 1,
            "freshly opened reader must reflect the open-time commit"
        );

        handle.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn prune_decayed_events_removes_docs_from_index() {
        let dir = unique_tmpdir("prune-decay");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60)).expect("open");
        let tx = handle.sender();

        // Append 5 events.
        let ids: Vec<EventId> = vec!['0', '1', '2', '3', '4']
            .into_iter()
            .map(make_event_id)
            .collect();
        for id in &ids {
            let learning = sample_learning(id.clone(), "rust.test", "body");
            tx.send(IndexerMsg::Append {
                event_id: id.clone(),
                learning,
            })
            .await
            .expect("send append");
        }
        flush(&handle).await.expect("flush");

        // Reload reader and confirm 5 docs.
        handle.reader().reload().expect("reload reader");
        assert_eq!(
            handle
                .reader()
                .searcher()
                .search(&AllQuery, &tantivy::collector::Count)
                .expect("count"),
            5,
            "5 docs after append"
        );

        // Prune 3 of the 5 events.
        let to_prune = ids[..3].to_vec();
        handle
            .prune_decayed_events(to_prune)
            .await
            .expect("prune_decayed_events");

        // Reload reader and confirm 2 docs remain.
        handle.reader().reload().expect("reload after prune");
        assert_eq!(
            handle
                .reader()
                .searcher()
                .search(&AllQuery, &tantivy::collector::Count)
                .expect("count after prune"),
            2,
            "2 docs remain after pruning 3"
        );

        drop(tx);
        handle.shutdown().await.expect("shutdown");
    }

    /// A tantivy 0.26.1 index (dreamd schema `index/1.3`) opens in place.
    /// The sentinel is not a managed segment, so only `remove_dir_all` deletes it.
    #[tokio::test]
    async fn index_from_0_26_opens_in_place() {
        use crate::index::{IndexManifest, SCHEMA_VERSION};

        let dir = unique_tmpdir("bzr1297-open");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let fixture =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bzr1297-index-1.3");

        let jsonl = agent_root.episodic_jsonl();
        std::fs::create_dir_all(jsonl.parent().unwrap()).unwrap();
        std::fs::copy(fixture.join("log.jsonl"), &jsonl).unwrap();

        let dreamd_dir = agent_root.dreamd_dir();
        std::fs::create_dir_all(&dreamd_dir).unwrap();
        std::fs::copy(
            fixture.join("index_manifest.json"),
            dreamd_dir.join(INDEX_MANIFEST_FILENAME),
        )
        .unwrap();
        let index_dir = dreamd_dir.join(INDEX_DIR_NAME);
        copy_tree_skip_locks(&fixture.join("index"), &index_dir);

        let sentinel = index_dir.join("bzr1297-keep");
        std::fs::write(&sentinel, b"keep\n").unwrap();

        let lock = writer_lock(&agent_root);
        let handle = TantivyIndexHandle::open(&agent_root, &lock, DEFAULT_COMMIT_CADENCE)
            .expect("open 0.26 index in place");

        assert_eq!(std::fs::read(&sentinel).expect("sentinel"), b"keep\n");

        let (_, fields) = build_schema();
        let now_sec = chrono::Utc::now().timestamp();
        let results = crate::recall(handle.reader(), &fields, "bzr1297-keep-token", 5, now_sec)
            .expect("recall fixture doc");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].skill_action, "rust::bzr1297::fixture");

        let manifest_text =
            std::fs::read_to_string(dreamd_dir.join(INDEX_MANIFEST_FILENAME)).unwrap();
        let manifest: IndexManifest = serde_json::from_str(&manifest_text).unwrap();
        assert_eq!(manifest.schema_version, SCHEMA_VERSION);

        handle.shutdown().await.expect("shutdown");
    }

    fn copy_tree_skip_locks(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == ".tantivy-writer.lock" || name_str == ".tantivy-meta.lock" {
                continue;
            }
            let to = dst.join(&name);
            if entry.file_type().unwrap().is_dir() {
                copy_tree_skip_locks(&entry.path(), &to);
            } else {
                std::fs::copy(entry.path(), &to).unwrap();
            }
        }
    }

    // Schema migration — self-healing rebuild surfaces provenance anchors

    #[tokio::test]
    async fn schema_migration_rebuilds_index_and_surfaces_anchors() {
        use crate::index::{IndexManifest, SCHEMA_VERSION};

        let dir = unique_tmpdir("schema-migrate");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);

        let id = make_event_id('M');
        let learning = AgentLearning {
            x_source: None,
            schema_version: "1.0.0".to_string(),
            id: id.clone(),
            timestamp: DateTime::parse_from_rfc3339("2026-05-14T08:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            pain: 7.0,
            importance: 8.0,
            pinned: false,
            skill_action: "rust::migration::anchor_test".to_string(),
            source_harness: "cursor".to_string(),
            content: "migration anchor marker token".to_string(),
        };
        prime_jsonl(&dir, &[learning]);

        let dreamd_dir = agent_root.dreamd_dir();
        std::fs::create_dir_all(&dreamd_dir).unwrap();
        std::fs::write(
            dreamd_dir.join(INDEX_MANIFEST_FILENAME),
            r#"{"schema_version":"index/1.2"}"#,
        )
        .unwrap();

        let lock = writer_lock(&agent_root);
        let handle = TantivyIndexHandle::open(&agent_root, &lock, DEFAULT_COMMIT_CADENCE)
            .expect("open after migration");

        let (_, fields) = build_schema();
        let now_sec = chrono::Utc::now().timestamp();
        let results = crate::recall(handle.reader(), &fields, "anchor marker", 5, now_sec)
            .expect("recall after migration rebuild");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].skill_action, "rust::migration::anchor_test");
        assert_eq!(results[0].source_harness, "cursor");

        let manifest_text =
            std::fs::read_to_string(dreamd_dir.join(INDEX_MANIFEST_FILENAME)).expect("manifest");
        let manifest: IndexManifest = serde_json::from_str(&manifest_text).expect("parse manifest");
        assert_eq!(manifest.schema_version, SCHEMA_VERSION);

        handle.shutdown().await.expect("shutdown");
    }

    #[test]
    fn tantivy_handle_satisfies_index_handle_trait() {
        fn assert_index_handle<H: IndexHandle>() {}
        assert_index_handle::<TantivyIndexHandle>();
    }

    #[tokio::test]
    async fn tantivy_handle_works_inside_project_index_map() {
        let dir_a = unique_tmpdir("map-a");
        let _ga = DirGuard(dir_a.clone());
        let dir_b = unique_tmpdir("map-b");
        let _gb = DirGuard(dir_b.clone());
        let root_a = AgentRoot::new(&dir_a);
        let root_b = AgentRoot::new(&dir_b);
        std::fs::create_dir_all(root_a.episodic_dir()).unwrap();
        std::fs::create_dir_all(root_b.episodic_dir()).unwrap();

        let mut map: ProjectIndexMap<TantivyIndexHandle> =
            ProjectIndexMap::new(ProjectIndexMapConfig {
                capacity: 2,
                idle_timeout: Duration::from_secs(3600),
            });

        let h_a_present = {
            let h = map
                .get_or_open(root_a.project_root(), |_| {
                    let lock_root_a = writer_lock(&root_a);
                    TantivyIndexHandle::open(&root_a, &lock_root_a, Duration::from_secs(60))
                })
                .expect("open A");
            h.touch();
            true
        };
        assert!(h_a_present);

        let _ = map
            .get_or_open(root_b.project_root(), |_| {
                let lock_root_b = writer_lock(&root_b);
                TantivyIndexHandle::open(&root_b, &lock_root_b, Duration::from_secs(60))
            })
            .expect("open B");
        assert_eq!(map.len(), 2, "below capacity, no eviction");

        // close_all drives `IndexHandle::close` on each handle. Inside the
        // runtime this aborts indexer tasks (see close() docs); this checks
        // that `ProjectIndexMap<H>` composes with the concrete handle type,
        // not the drain guarantee.
        map.close_all();
        assert_eq!(map.len(), 0);
    }

    /// `IndexHandle::close` from inside a tokio runtime takes the abort branch
    /// (no `block_in_place` without `rt-multi-thread`). It must return `Ok`
    /// promptly rather than block on the indexer's `JoinHandle`. Called
    /// directly, not only as a side effect of `ProjectIndexMap::close_all`.
    #[tokio::test]
    async fn close_inside_runtime_aborts_indexer_and_returns_ok() {
        let dir = unique_tmpdir("close-in-rt");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60)).expect("open");
        let sender = handle.sender();
        assert!(tokio::runtime::Handle::try_current().is_ok());

        IndexHandle::close(handle).expect("close inside runtime returns Ok");

        // The aborted task drops its receiver once the runtime polls it.
        tokio::time::timeout(Duration::from_secs(5), sender.closed())
            .await
            .expect("indexer task must be gone after close");
    }

    // Open heals a divergence between the JSONL and the index. The
    // `assess_index_freshness` cases live in `index_freshness::tests`.

    #[tokio::test]
    async fn open_heals_jsonl_index_divergence() {
        let dir = unique_tmpdir("open-heal");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let id_a = make_event_id('A');
        let id_b = make_event_id('B');

        // Index event A through the normal open path.
        prime_jsonl(&dir, &[sample_learning(id_a.clone(), "rust.test", "first")]);
        let lock = writer_lock(&agent_root);
        let handle = TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60))
            .expect("open baseline");
        handle.shutdown().await.expect("shutdown baseline");

        // Simulate crash after JSONL sync_data but before indexer caught up:
        // append B directly to the episodic log while watermark still at A.
        let jsonl_path = agent_root.episodic_jsonl();
        let mut line =
            serde_json::to_string(&sample_learning(id_b.clone(), "rust.test", "second")).unwrap();
        line.push('\n');
        std::fs::OpenOptions::new()
            .append(true)
            .open(&jsonl_path)
            .unwrap()
            .write_all(line.as_bytes())
            .unwrap();

        let before = assess_index_freshness(&agent_root).expect("assess before");
        assert!(
            before.stale,
            "before the reopen it must be stale: {before:?}"
        );
        assert_eq!(before.unindexed_count, 1);

        let handle2 =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60)).expect("reopen");
        handle2.shutdown().await.expect("shutdown reopen");

        let after = assess_index_freshness(&agent_root).expect("assess after");
        assert!(!after.stale, "after the reopen it must be fresh: {after:?}");
        assert_eq!(
            count_docs(&agent_root),
            2,
            "A from the first open + B from the coverage pass"
        );
    }

    /// Open writes `index_doc` before the watermark. A second open of the
    /// same ids does not append a duplicate line.
    #[tokio::test]
    async fn open_records_index_doc_and_skips_a_duplicate() {
        let dir = unique_tmpdir("open-ledger");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let id_a = make_event_id('A');
        let id_b = make_event_id('B');

        prime_jsonl(&dir, &[sample_learning(id_a.clone(), "rust.test", "first")]);
        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60)).expect("open");
        handle.shutdown().await.expect("shutdown");

        let ledger = agent_root.provenance_ledger();
        let lines = std::fs::read_to_string(&ledger).expect("ledger after first open");
        assert_eq!(lines.matches("\"kind\":\"index_doc\"").count(), 1);
        assert!(lines.contains(id_a.as_str()));
        assert!(
            !lines.contains("lsn_"),
            "semantic docs are not index_doc edges"
        );

        // Watermark lost after the edge was written: the next open covers A
        // again, and the ledger already holds its edge.
        std::fs::remove_file(agent_root.dreamd_dir().join(INDEX_PROGRESS_FILENAME)).unwrap();
        let handle = TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60))
            .expect("reopen A");
        handle.shutdown().await.expect("shutdown reopen A");
        let lines = std::fs::read_to_string(&ledger).unwrap();
        assert_eq!(
            lines.matches("\"kind\":\"index_doc\"").count(),
            1,
            "idempotent append keeps one line"
        );

        let mut extra =
            serde_json::to_string(&sample_learning(id_b.clone(), "rust.test", "second")).unwrap();
        extra.push('\n');
        std::fs::OpenOptions::new()
            .append(true)
            .open(agent_root.episodic_jsonl())
            .unwrap()
            .write_all(extra.as_bytes())
            .unwrap();
        let handle = TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60))
            .expect("reopen B");
        handle.shutdown().await.expect("shutdown reopen B");
        let lines = std::fs::read_to_string(&ledger).unwrap();
        assert_eq!(lines.matches("\"kind\":\"index_doc\"").count(), 2);
        assert!(lines.contains(id_b.as_str()));
    }

    /// An append that met a full indexer channel is still searchable after the
    /// ordinary flush — no restart, no coverage pass.
    ///
    /// A capacity-1 channel sits in front of the real [`TantivyIndexHandle`]
    /// sender, pre-filled so there is no room for the coordinator's `send`. The
    /// forwarder that relays into the live indexer is held shut by `gate_rx` so
    /// the channel *stays* full until the test opens the gate — an ungated forwarder
    /// would drain the filler before the coordinator ever sent, and the
    /// coordinator would never meet a full channel at all. The coordinator inbox
    /// is capacity 1 for the same reason as
    /// [`coordinator_blocks_then_delivers_when_indexer_channel_full`]: the
    /// second `coord_tx.send` cannot return until the coordinator has dequeued
    /// the append. Only then is the gate opened.
    ///
    /// Because the coordinator awaits instead of shedding, the marker token
    /// reaches Tantivy through the normal path and recall finds it. Under a
    /// drop-on-`Full` regression the token never reaches the indexer and the
    /// recall assertion fails. No reopen and no resync runs here, so nothing
    /// else could have indexed it.
    ///
    /// The `unix` gate is no longer needed: `MemoryCoordinator::open_at`'s
    /// `indexer_tx` parameter is not `#[cfg(unix)]`, and nothing here is
    /// Unix-only. It can be removed once this test passes on Windows.
    #[cfg(unix)]
    #[tokio::test]
    async fn full_indexer_channel_still_reaches_recall_after_flush() {
        let dir = unique_tmpdir("chan-full-recall");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let lock = writer_lock(&agent_root);
        let handle = TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(60))
            .expect("open index");
        let real_tx = handle.sender();

        // Capacity 1, pre-filled — the coordinator's `send` blocks for a slot.
        let (idx_tx, mut idx_rx) = mpsc::channel::<IndexerMsg>(1);
        idx_tx
            .send(IndexerMsg::Append {
                event_id: make_event_id('Z'),
                learning: sample_learning(make_event_id('Z'), "rust.test", "filler"),
            })
            .await
            .unwrap();

        // Forward everything the coordinator queues into the real indexer, FIFO
        // — but not before `gate_tx` fires. Ungated, this would empty the
        // capacity-1 channel immediately and the coordinator would never meet a
        // full one, leaving the test vacuous.
        let (gate_tx, gate_rx) = oneshot::channel::<()>();
        let forwarder = tokio::spawn(async move {
            let _ = gate_rx.await;
            while let Some(msg) = idx_rx.recv().await {
                if real_tx.send(msg).await.is_err() {
                    break;
                }
            }
        });

        // Capacity 1 so the `Shutdown` send below cannot return until the
        // coordinator has dequeued the append.
        let (coord_tx, coord_rx) = mpsc::channel::<MemoryCoordinatorMsg>(1);
        let coord = MemoryCoordinator::open_at(
            &agent_root.episodic_jsonl(),
            agent_root.project_root(),
            coord_rx,
            Some(idx_tx),
        )
        .expect("open coord");
        let coord_handle = tokio::spawn(coord.run());

        let unique = "channel_saturation_marker_token";
        let (resp_tx, resp_rx) = oneshot::channel();
        coord_tx
            .send(MemoryCoordinatorMsg::AppendLearning {
                evidence: crate::labels::AppendEvidence::in_process(),
                learning: sample_learning(make_event_id('0'), "rust.test", unique),
                client_dedup_key: None,
                response_tx: resp_tx,
            })
            .await
            .expect("send append");

        // The inbox permit frees at the coordinator's `recv`, so this returning
        // proves only that the append was dequeued; on the current-thread test
        // runtime the coordinator then runs on to its first await — the indexer
        // `send`, which has no room — before this task is polled again. The
        // recall assertion below, not this timing, is what makes the test sound:
        // the point of the gate is that the filler is still occupying the
        // channel's one slot when the coordinator routes.
        let (sh_tx, sh_rx) = oneshot::channel();
        coord_tx
            .send(MemoryCoordinatorMsg::Shutdown { response_tx: sh_tx })
            .await
            .unwrap();

        // Release the forwarder; the parked send can now make progress.
        gate_tx.send(()).expect("open forwarder gate");

        tokio::time::timeout(Duration::from_secs(5), resp_rx)
            .await
            .expect("append must not hang behind a full indexer channel")
            .expect("recv")
            .expect("append must succeed when the indexer channel is full");

        tokio::time::timeout(Duration::from_secs(5), sh_rx)
            .await
            .expect("shutdown ack must not hang behind a full indexer channel")
            .unwrap();
        coord_handle.await.unwrap();
        // Coordinator dropped => `idx_tx` dropped => the forwarder drains and
        // exits, so the real indexer has both messages before the flush.
        forwarder.await.expect("forwarder joined");

        flush(&handle).await.expect("flush");
        handle.reader().reload().expect("reload after flush");

        let (_, fields) = build_schema();
        let now_sec = chrono::Utc::now().timestamp();
        let hits = crate::recall(handle.reader(), &fields, unique, 5, now_sec)
            .expect("recall after flush");
        assert!(
            !hits.is_empty(),
            "an append queued behind a full indexer channel must be recallable \
             after the ordinary flush, with no reopen"
        );

        let fresh = assess_index_freshness(&agent_root).expect("assess after flush");
        assert!(
            !fresh.stale,
            "backpressured append must leave the index fresh: {fresh:?}"
        );

        handle.shutdown().await.expect("shutdown");
    }

    // The persist step, the failpoint, and resync (BZR-1236).

    /// The id `index_progress.json` holds, or `None` when the file is absent.
    fn progress_id(agent_root: &AgentRoot) -> Option<String> {
        let path = agent_root.dreamd_dir().join(INDEX_PROGRESS_FILENAME);
        let bytes = std::fs::read(path).ok()?;
        serde_json::from_slice::<IndexProgress>(&bytes)
            .expect("parse progress")
            .last_indexed_id
    }

    /// The `from` of every `index_doc` line in the ledger, sorted.
    fn index_doc_edges(agent_root: &AgentRoot) -> Vec<String> {
        let body = std::fs::read_to_string(agent_root.provenance_ledger()).unwrap_or_default();
        let mut ids: Vec<String> = body
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("ledger line"))
            .filter(|v| v["kind"] == "index_doc")
            .map(|v| v["from"].as_str().expect("from").to_owned())
            .collect();
        ids.sort();
        ids
    }

    /// A committed view of the on-disk index, opened fresh.
    fn fresh_reader(agent_root: &AgentRoot) -> RecallReader {
        let index = Index::open_in_dir(agent_root.dreamd_dir().join(INDEX_DIR_NAME))
            .expect("open index for read");
        let reader = RecallReader::open(&index, ReloadPolicy::Manual).expect("reader");
        reader.reload().expect("reload reader");
        reader
    }

    fn jsonl_line(learning: &AgentLearning) -> String {
        let mut line = serde_json::to_string(learning).unwrap();
        line.push('\n');
        line
    }

    /// Replace the log the way `git checkout` does: write a sibling, rename it over.
    fn replace_by_rename(jsonl: &Path, bytes: &[u8]) {
        let sibling = jsonl.with_extension("checkout");
        std::fs::write(&sibling, bytes).unwrap();
        std::fs::rename(&sibling, jsonl).unwrap();
    }

    #[tokio::test]
    async fn watermark_is_the_largest_committed_id() {
        let dir = unique_tmpdir("watermark-max");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(3600)).expect("open");
        for c in ['Z', 'A'] {
            let id = make_event_id(c);
            handle
                .sender()
                .send(IndexerMsg::Append {
                    event_id: id.clone(),
                    learning: sample_learning(id, "rust.test", "body"),
                })
                .await
                .unwrap();
        }
        flush(&handle).await.expect("flush");

        assert_eq!(
            progress_id(&agent_root).as_deref(),
            Some(make_event_id('Z').as_str()),
            "the watermark is the largest committed id, not the last to arrive"
        );
        handle.shutdown().await.expect("shutdown");
    }

    /// A message-site commit is the persist step too: it records the pending
    /// appends it commits.
    #[tokio::test]
    async fn prune_commit_records_pending_appends() {
        let dir = unique_tmpdir("prune-persist");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(3600)).expect("open");
        let id = make_event_id('A');
        handle
            .sender()
            .send(IndexerMsg::Append {
                event_id: id.clone(),
                learning: sample_learning(id.clone(), "rust.test", "body"),
            })
            .await
            .unwrap();
        handle
            .prune_decayed_events(vec![])
            .await
            .expect("prune_decayed_events");

        assert_eq!(index_doc_edges(&agent_root), vec![id.to_string()]);
        assert_eq!(progress_id(&agent_root).as_deref(), Some(id.as_str()));
        handle.shutdown().await.expect("shutdown");
    }

    /// BZR-1243: the mark moves only at the end of a successful persist step.
    #[tokio::test]
    async fn commit_mark_moves_only_after_a_successful_persist() {
        let dir = unique_tmpdir("commit-mark");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(3600)).expect("open");
        let opened = handle.commit_mark();
        assert_eq!(opened, CommitMark::default(), "an empty store's open");

        let learning = sample_learning(make_event_id('A'), "rust.test", "alpha");
        prime_jsonl(&dir, std::slice::from_ref(&learning));
        handle
            .sender()
            .send(IndexerMsg::Append {
                event_id: learning.id.clone(),
                learning: learning.clone(),
            })
            .await
            .unwrap();
        let failpoint = agent_root.dreamd_dir().join("failpoint-after-commit");
        std::fs::write(&failpoint, b"").unwrap();
        assert!(
            flush(&handle).await.is_err(),
            "precondition: the failpoint fails the persist step"
        );
        assert_eq!(handle.commit_mark(), opened);

        std::fs::remove_file(&failpoint).unwrap();
        flush(&handle).await.expect("flush");
        assert_eq!(
            handle.commit_mark(),
            CommitMark {
                last_indexed_id: Some(learning.id.clone()),
                committed_appends: 1,
            }
        );
        handle.shutdown().await.expect("shutdown");
    }

    /// A commit lands, then the process dies before the edges and the
    /// watermark. The next open leaves one document per event and backfills
    /// both.
    #[tokio::test]
    async fn crash_between_commit_and_progress_leaves_one_doc_per_event() {
        let dir = unique_tmpdir("crash-persist");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();
        let progress_path = agent_root.dreamd_dir().join(INDEX_PROGRESS_FILENAME);

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(3600)).expect("open");
        let failpoint = agent_root.dreamd_dir().join("failpoint-after-commit");
        std::fs::write(&failpoint, b"").unwrap();
        let a = sample_learning(make_event_id('A'), "rust.test", "alpha");
        let b = sample_learning(make_event_id('B'), "rust.test", "beta");
        // Durable in the log first, as the coordinator does.
        prime_jsonl(&dir, &[a.clone(), b.clone()]);
        for learning in [a.clone(), b.clone()] {
            handle
                .sender()
                .send(IndexerMsg::Append {
                    event_id: learning.id.clone(),
                    learning,
                })
                .await
                .unwrap();
        }
        assert!(
            flush(&handle).await.is_err(),
            "the failpoint stops the persist step after the commit"
        );
        handle.shutdown().await.expect("shutdown");
        assert!(!progress_path.exists(), "no watermark after the crash");
        assert!(
            index_doc_edges(&agent_root).is_empty(),
            "no index_doc edge after the crash"
        );

        std::fs::remove_file(&failpoint).unwrap();
        let handle = TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(3600))
            .expect("reopen");

        let violations = crate::invariants::check_store(&agent_root, Some(handle.reader()))
            .expect("check_store");
        assert!(violations.is_empty(), "{violations:?}");
        assert_eq!(progress_id(&agent_root).as_deref(), Some(b.id.as_str()));
        assert_eq!(
            index_doc_edges(&agent_root),
            vec![a.id.to_string(), b.id.to_string()]
        );
        handle.shutdown().await.expect("shutdown reopen");
    }

    /// An append that finds the log replaced makes the coordinator send
    /// `Resync`, and the indexer indexes the line the replacement brought in.
    ///
    /// Unix-only, and the gate is still needed: the coordinator checks the
    /// log's identity before an append (`ensure_live_log`) only on Unix, so off
    /// Unix it never notices the replacement and never sends `Resync`.
    #[cfg(unix)]
    #[tokio::test]
    async fn resync_on_append_mismatch_indexes_a_merged_line() {
        let dir = unique_tmpdir("resync-append");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();
        let jsonl = agent_root.episodic_jsonl();

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(3600)).expect("open");
        let (coord_tx, coord_rx) = mpsc::channel::<MemoryCoordinatorMsg>(8);
        let coord = MemoryCoordinator::open_at(
            &jsonl,
            agent_root.project_root(),
            coord_rx,
            Some(handle.sender()),
        )
        .expect("open coord");
        let coord_handle = tokio::spawn(coord.run());
        let append = |content: &'static str| {
            let coord_tx = coord_tx.clone();
            async move {
                let (resp_tx, resp_rx) = oneshot::channel();
                coord_tx
                    .send(MemoryCoordinatorMsg::AppendLearning {
                        evidence: crate::labels::AppendEvidence::in_process(),
                        learning: sample_learning(make_event_id('0'), "rust.test", content),
                        client_dedup_key: None,
                        response_tx: resp_tx,
                    })
                    .await
                    .expect("send append");
                resp_rx.await.expect("recv").expect("append ok");
            }
        };

        append("x before the merge").await;
        let mut merged = std::fs::read(&jsonl).unwrap();
        // Sorts below every id the coordinator mints today.
        let m = sample_learning(make_event_id('M'), "rust.test", "merged from a branch");
        merged.extend_from_slice(jsonl_line(&m).as_bytes());
        replace_by_rename(&jsonl, &merged);
        append("y after the merge").await;
        flush(&handle).await.expect("flush");
        handle.reader().reload().expect("reload");

        let violations = crate::invariants::check_store(&agent_root, Some(handle.reader()))
            .expect("check_store");
        assert!(violations.is_empty(), "{violations:?}");

        let (sh_tx, sh_rx) = oneshot::channel();
        coord_tx
            .send(MemoryCoordinatorMsg::Shutdown { response_tx: sh_tx })
            .await
            .unwrap();
        sh_rx.await.unwrap();
        coord_handle.await.unwrap();
        handle.shutdown().await.expect("shutdown");
    }

    /// With no coordinator to notice, the tick finds a log replaced by rename
    /// and runs the coverage pass.
    #[cfg(unix)]
    #[tokio::test]
    async fn tick_resync_indexes_a_log_replaced_by_rename() {
        let dir = unique_tmpdir("resync-tick");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let a = sample_learning(make_event_id('A'), "rust.test", "alpha");
        let b = sample_learning(make_event_id('B'), "rust.test", "beta");
        prime_jsonl(&dir, std::slice::from_ref(&a));

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_millis(50)).expect("open");
        replace_by_rename(
            &agent_root.episodic_jsonl(),
            [jsonl_line(&a), jsonl_line(&b)].concat().as_bytes(),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let violations =
                crate::invariants::check_store(&agent_root, Some(&fresh_reader(&agent_root)))
                    .expect("check_store");
            if violations.is_empty() {
                break;
            }
            if Instant::now() >= deadline {
                panic!("the tick did not cover the replaced log within 5s: {violations:?}");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        handle.shutdown().await.expect("shutdown");
    }

    /// A test-side `Resync` reports what the pass did.
    #[tokio::test]
    async fn resync_reports_the_ids_it_added() {
        let dir = unique_tmpdir("resync-report");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(3600)).expect("open");
        prime_jsonl(
            &dir,
            &[sample_learning(make_event_id('A'), "rust.test", "alpha")],
        );

        let report = handle.resync().await.expect("resync");

        assert_eq!(report.added, 1, "{report:?}");
        assert_eq!(
            progress_id(&agent_root).as_deref(),
            Some(make_event_id('A').as_str())
        );
        handle.shutdown().await.expect("shutdown");
    }

    /// `is_schema_incompatible` gates a `remove_dir_all` of the index cache, so
    /// it must fire on a real tantivy schema mismatch and on nothing else.
    /// The false-positive cases below are the reason it matches the typed
    /// `SchemaIncompatible` variant rather than any substring.
    #[test]
    fn schema_incompat_matches_tantivy_schema_error_only() {
        // The real trigger: `tantivy_to_index` maps `TantivyError::SchemaError`
        // onto the typed variant (BZR-170).
        let schema_err = tantivy_to_index(tantivy::TantivyError::SchemaError(
            "field 'skill_action' not found".to_string(),
        ));
        assert!(
            matches!(schema_err, IndexError::SchemaIncompatible(_)),
            "a tantivy SchemaError must map to SchemaIncompatible: {schema_err:?}"
        );
        assert!(
            is_schema_incompatible(&schema_err),
            "a tantivy SchemaError must trigger the rebuild: {schema_err:?}"
        );

        // The gate matches the variant, not a rendering: a `Tantivy` payload
        // that merely reads like a schema error must not wipe (BZR-170).
        let lookalike = IndexError::Tantivy("Schema error: 'x' not found".to_string());
        assert!(
            !is_schema_incompatible(&lookalike),
            "only the SchemaIncompatible variant may trigger a wipe: {lookalike:?}"
        );

        // Every other tantivy error stays `Tantivy`.
        let other = tantivy_to_index(tantivy::TantivyError::InvalidArgument(
            "schema mentioned in passing".to_string(),
        ));
        assert!(
            matches!(other, IndexError::Tantivy(_)),
            "a non-schema tantivy error must stay Tantivy: {other:?}"
        );
        assert!(!is_schema_incompatible(&other));

        // A store whose path merely contains "schema" must not wipe the index.
        // `tantivy_io_to_index` embeds the directory path in its message.
        let path_err = IndexError::TantivyDirectory(
            "Failed to open the directory: \
             '/home/dev/schema-tools/.agent/.dreamd/index'"
                .to_string(),
        );
        assert!(
            !is_schema_incompatible(&path_err),
            "a path containing 'schema' must not trigger a wipe: {path_err:?}"
        );

        // A tantivy index-*format* mismatch renders through Incompatibility's
        // Debug and contains neither "incompatible" nor "schema error:". It
        // stays a loud error rather than a silent rebuild.
        let format_err = IndexError::Tantivy(
            "Library version: 6, index version: 5. Change tantivy to a \
             version compatible with index format 5 (e.g. 0.21.x) and rebuild \
             your project."
                .to_string(),
        );
        assert!(
            !is_schema_incompatible(&format_err),
            "an index-format mismatch must not be treated as a schema rebuild: {format_err:?}"
        );

        // Plain io failures must never wipe a healthy index.
        let io_err = io_to_index(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "permission denied",
        ));
        assert!(
            !is_schema_incompatible(&io_err),
            "a permission error must not trigger a wipe: {io_err:?}"
        );
    }

    // The semantic (LESSONS.md) pass at the pure-helper level (AILAB-205).
    // End-to-end recall behavior lives in tests/semantic_indexing.rs.

    /// In-RAM writer, so these cases exercise the pass without a 50 MB
    /// on-disk writer heap or a tokio task.
    fn ram_writer() -> (Index, IndexWriter<TantivyDocument>, SchemaFields) {
        let (schema, fields) = build_schema();
        let index = Index::create_in_ram(schema);
        let writer = index.writer(15_000_000).expect("create writer");
        (index, writer, fields)
    }

    fn write_lessons(
        agent_root: &AgentRoot,
        cluster_key: &str,
        lessons: Vec<crate::lessons::Lesson>,
    ) {
        std::fs::create_dir_all(agent_root.semantic_dir()).unwrap();
        crate::lessons::write_lessons_file(
            &agent_root.lessons_md(),
            &crate::lessons::LessonsFile {
                last_updated: DateTime::parse_from_rfc3339("2026-05-20T00:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
                prompt_version: "dream-cycle/v1.1@2026-05-13".to_string(),
                cluster_key: cluster_key.to_string(),
                citations: Vec::new(),
                lessons,
            },
        )
        .expect("write LESSONS.md");
    }

    fn lesson(id: &str, content: &str) -> crate::lessons::Lesson {
        crate::lessons::Lesson {
            id: id.to_string(),
            content: content.to_string(),
            pinned: false,
        }
    }

    /// The BZR-1242 store: three `rust::eh::unwrap` and two `rust::eh::expect`
    /// events about "quokka", and a `rust::eh` lesson whose exemplar is the
    /// first unwrap event. Returns the unwrap ids and the expect ids.
    fn seed_quokka_store(dir: &Path, agent_root: &AgentRoot) -> (Vec<EventId>, Vec<EventId>) {
        let unwrap: Vec<EventId> = ['0', '1', '2'].map(make_event_id).to_vec();
        let expect: Vec<EventId> = ['3', '4'].map(make_event_id).to_vec();
        let events: Vec<AgentLearning> = unwrap
            .iter()
            .map(|id| sample_learning(id.clone(), "rust::eh::unwrap", "quokka unwrap"))
            .chain(
                expect
                    .iter()
                    .map(|id| sample_learning(id.clone(), "rust::eh::expect", "quokka expect")),
            )
            .collect();
        prime_jsonl(dir, &events);
        write_lessons(
            agent_root,
            "rust::eh",
            vec![lesson(unwrap[0].as_str(), "quokka: prefer ? over unwrap")],
        );
        (unwrap, expect)
    }

    /// BZR-1242: a lesson's recall recurrence is its `cluster_key`'s subtree
    /// count, and each episodic doc's is its own key's.
    #[tokio::test]
    async fn lesson_doc_recurrence_is_its_cluster_subtree() {
        let dir = unique_tmpdir("lesson-subtree");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let (unwrap, expect) = seed_quokka_store(&dir, &agent_root);

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, DEFAULT_COMMIT_CADENCE).expect("open");
        let (_, fields) = build_schema();
        let now_sec = chrono::Utc::now().timestamp();
        let results =
            crate::recall(handle.reader(), &fields, "quokka", 10, now_sec).expect("recall");
        let mut got: Vec<(String, u64)> = results
            .iter()
            .map(|r| (r.event_id.clone(), r.recurrence))
            .collect();
        got.sort();
        let mut want: Vec<(String, u64)> = vec![(semantic_event_id(unwrap[0].as_str()), 5)];
        want.extend(unwrap.iter().map(|id| (id.as_str().to_owned(), 3)));
        want.extend(expect.iter().map(|id| (id.as_str().to_owned(), 2)));
        want.sort();
        assert_eq!(got, want);

        // Over nested keys the subtree rule gives no mismatch. The fixture
        // leaves the exemplar unpinned.
        assert_eq!(
            crate::invariants::check_store(&agent_root, Some(handle.reader()))
                .expect("check_store"),
            vec![crate::invariants::Violation::UnpinnedCitation {
                id: unwrap[0].as_str().to_owned()
            }]
        );
        handle.shutdown().await.expect("shutdown");
    }

    /// BZR-1468 test 4: the recall body's ids are the indexed ids, a lesson
    /// hit's is its `lsn_` id, and every event hit's parses as an `EventId`.
    #[tokio::test]
    async fn recall_json_ids_are_the_indexed_ids() {
        let dir = unique_tmpdir("recall-json-ids");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let (unwrap, _) = seed_quokka_store(&dir, &agent_root);

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, DEFAULT_COMMIT_CADENCE).expect("open");
        let (_, fields) = build_schema();
        let now_sec = chrono::Utc::now().timestamp();
        let json = crate::memory_store::recall_to_json(handle.reader(), "quokka", 10, now_sec)
            .expect("recall_to_json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        let hits = value["results"].as_array().expect("results array");

        let mut got: Vec<String> = hits
            .iter()
            .map(|h| h["id"].as_str().expect("a string id").to_owned())
            .collect();
        got.sort();
        let mut want: Vec<String> = crate::recall(handle.reader(), &fields, "quokka", 10, now_sec)
            .expect("recall")
            .into_iter()
            .map(|r| r.event_id)
            .collect();
        want.sort();
        assert_eq!(want.len(), 6, "five events and one lesson match: {want:?}");
        assert_eq!(got, want, "{json}");

        let lessons: Vec<&serde_json::Value> =
            hits.iter().filter(|h| h["source"] == "semantic").collect();
        assert_eq!(lessons.len(), 1, "{json}");
        assert_eq!(
            lessons[0]["id"],
            semantic_event_id(unwrap[0].as_str()),
            "{json}"
        );
        for hit in hits.iter().filter(|h| h["source"] == "episodic") {
            let id = hit["id"].as_str().expect("a string id");
            assert!(
                EventId::parse(id).is_ok(),
                "an event hit's id must parse as an EventId: {id:?}"
            );
        }
        handle.shutdown().await.expect("shutdown");
    }

    /// DMD-66: default recall gives the same answers after every derived
    /// file is deleted and the index is rebuilt from the log.
    ///
    /// The store holds lessons, a pinned event and an archived event (in a
    /// decay snapshot, which is not the log). Recall runs a fixed query set
    /// at a pinned clock, and the oracle is byte equality of the recall
    /// body, so ids, order and scores must all match. The query set reaches
    /// every indexed document, so a rebuild that drops one changes an answer.
    ///
    /// Derived files are deleted by name, after the first handle has shut
    /// its indexer down: the index directory, `index_manifest.json`,
    /// `index_progress.json` and `semantic_pass.json`. That is what
    /// `dreamd doctor --repair` removes, plus the semantic pass record. The
    /// writer lock, the WAL, the provenance ledger and the logs stay.
    /// `LESSONS.md` and `semantic/recurrence_counts.json` stay too: a dream
    /// cycle writes them, the open path does not, and recall reads only
    /// `LESSONS.md`.
    #[tokio::test]
    async fn recall_is_unchanged_after_a_rebuild_from_the_log() {
        // 2026-06-01T00:00:00Z, after every fixture timestamp.
        const NOW_SEC: i64 = 1_780_272_000;
        const QUERIES: [&str; 6] = [
            "quokka",
            "axum handler",
            "tokio runtime",
            "pinned anchor",
            "archived marmot",
            "prefer",
        ];

        let dir = unique_tmpdir("rebuild-equivalence");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);

        let id = |c: char| make_event_id(c);
        let at = |rfc: &str| {
            DateTime::parse_from_rfc3339(rfc)
                .unwrap()
                .with_timezone(&Utc)
        };
        let mut events = vec![
            sample_learning(
                id('0'),
                "rust::eh::unwrap",
                "quokka unwrap in the axum handler",
            ),
            sample_learning(id('1'), "rust::eh::unwrap", "quokka unwrap again"),
            sample_learning(id('2'), "rust::eh::expect", "quokka expect message"),
            sample_learning(id('3'), "rust::axum", "axum handler needs IntoResponse"),
            sample_learning(id('4'), "rust::tokio", "tokio runtime blocks on sync io"),
            sample_learning(
                id('5'),
                "rust::tokio",
                "tokio runtime spawn_blocking for files",
            ),
            sample_learning(
                id('6'),
                "ops::anchor",
                "pinned anchor: never force push main",
            ),
        ];
        events[1].timestamp = at("2026-05-20T08:00:00Z");
        events[3].pain = 8.0;
        events[4].importance = 2.0;
        events[5].timestamp = at("2026-04-01T08:00:00Z");
        events[6].pinned = true;
        prime_jsonl(&dir, &events);
        write_lessons(
            &agent_root,
            "rust::eh",
            vec![lesson(
                events[0].id.as_str(),
                "quokka: prefer ? over unwrap",
            )],
        );
        // Archived: in a decay snapshot, not the log, so recall never sees it.
        let archived = sample_learning(
            id('7'),
            "rust::old",
            "archived marmot quokka axum tokio prefer",
        );
        let snapshot = agent_root.snapshot_file("2026-05-01");
        std::fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
        std::fs::write(
            &snapshot,
            format!("{}\n", serde_json::to_string(&archived).unwrap()),
        )
        .unwrap();

        let answers = |handle: &TantivyIndexHandle| -> Vec<String> {
            QUERIES
                .iter()
                .map(|q| {
                    crate::memory_store::recall_to_json(handle.reader(), q, 100, NOW_SEC)
                        .expect("recall_to_json")
                })
                .collect()
        };

        let lock = writer_lock(&agent_root);
        let handle =
            TantivyIndexHandle::open(&agent_root, &lock, DEFAULT_COMMIT_CADENCE).expect("open");
        let before = answers(&handle);
        handle.shutdown().await.expect("shutdown");

        // Every log event and the lesson come back for some query, and the
        // archived event for none, so the comparison sees every document.
        let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for body in &before {
            let value: serde_json::Value = serde_json::from_str(body).expect("json");
            for hit in value["results"].as_array().expect("results") {
                seen.insert(hit["id"].as_str().expect("id").to_owned());
            }
        }
        let mut want: std::collections::BTreeSet<String> =
            events.iter().map(|e| e.id.as_str().to_owned()).collect();
        want.insert(semantic_event_id(events[0].id.as_str()));
        assert_eq!(
            seen, want,
            "the query set must reach every indexed document"
        );

        let dreamd_dir = agent_root.dreamd_dir();
        let index_dir = dreamd_dir.join(INDEX_DIR_NAME);
        assert!(index_dir.is_dir(), "the first open built an index");
        std::fs::remove_dir_all(&index_dir).expect("delete index/");
        for name in [
            INDEX_MANIFEST_FILENAME,
            INDEX_PROGRESS_FILENAME,
            SEMANTIC_PASS_FILENAME,
        ] {
            match std::fs::remove_file(dreamd_dir.join(name)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => panic!("delete {name}: {e}"),
            }
        }

        let handle = TantivyIndexHandle::open(&agent_root, &lock, DEFAULT_COMMIT_CADENCE)
            .expect("reopen rebuilds from the log");
        let after = answers(&handle);
        handle.shutdown().await.expect("shutdown");

        for ((q, b), a) in QUERIES.iter().zip(&before).zip(&after) {
            assert_eq!(b, a, "recall for {q:?} changed after the rebuild");
        }
    }

    #[test]
    fn semantic_event_id_namespaces_the_exemplar_id() {
        let raw = make_event_id('0');
        let id = semantic_event_id(raw.as_str());
        assert!(
            id.starts_with("lsn_"),
            "lesson ids carry the lsn_ namespace"
        );
        assert_ne!(
            id,
            raw.as_str(),
            "a lesson must never carry its exemplar's raw id — both delete \
             paths key on event_id"
        );
        assert!(
            id.ends_with(raw.as_str()),
            "provenance stays one hop away: the exemplar id is recoverable"
        );
    }

    #[test]
    fn semantic_pass_clears_the_layer_when_lessons_md_is_missing() {
        let dir = unique_tmpdir("sem-missing");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let (_index, mut writer, fields) = ram_writer();

        let outcome = index_semantic_lessons(&mut writer, &fields, &agent_root).expect("pass ok");
        assert_eq!(
            outcome,
            SemanticPassOutcome {
                indexed: 0,
                skipped: 0,
                touched: true,
            },
            "AILAB-699: an absent LESSONS.md means zero lessons, so the pass \
             deletes the semantic layer and reports touched — otherwise a \
             retired lesson keeps answering recall until restart. On a store \
             that never dreamed this is an empty-layer delete plus a commit."
        );
    }

    /// Commit `writer`, then count the live documents carrying `layer`.
    ///
    /// `layer` is STRING (raw-tokenized), so a `TermQuery` over it is the same
    /// exact match the pass deletes with.
    fn count_layer(
        index: &Index,
        writer: &mut IndexWriter<TantivyDocument>,
        fields: &SchemaFields,
        layer: Layer,
    ) -> usize {
        writer.commit().unwrap();
        let reader = index.reader().unwrap();
        reader.reload().unwrap();
        let term = tantivy::Term::from_field_text(fields.layer, layer.as_str());
        let query = tantivy::query::TermQuery::new(term, tantivy::schema::IndexRecordOption::Basic);
        reader
            .searcher()
            .search(&query, &tantivy::collector::Count)
            .unwrap()
    }

    #[test]
    fn semantic_pass_retires_an_indexed_lesson_when_lessons_md_is_unlinked() {
        let dir = unique_tmpdir("sem-retire");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let exemplar = make_event_id('0');
        let mate = make_event_id('1');
        // Both episodic events sit in the lesson's cluster: if retirement
        // deleted by cluster_key instead of layer it would take them too.
        let events = [
            sample_learning(exemplar.clone(), "rust::eh", "unwrap panicked"),
            sample_learning(mate.clone(), "rust::eh::unwrap", "and again"),
        ];
        prime_jsonl(&dir, &events);
        write_lessons(
            &agent_root,
            "rust::eh",
            vec![lesson(exemplar.as_str(), "prefer ? over unwrap")],
        );
        let (index, mut writer, fields) = ram_writer();
        for event in &events {
            add_document(&mut writer, &fields, event).expect("index episodic event");
        }

        index_semantic_lessons(&mut writer, &fields, &agent_root).expect("first pass ok");
        assert_eq!(
            count_layer(&index, &mut writer, &fields, Layer::Semantic),
            1,
            "the lesson is indexed before retirement"
        );

        // The no-promotion dream cycle's unlink.
        std::fs::remove_file(agent_root.lessons_md()).expect("unlink LESSONS.md");

        let outcome = index_semantic_lessons(&mut writer, &fields, &agent_root).expect("pass ok");
        assert!(outcome.touched, "the retiring pass must force a commit");

        assert_eq!(
            count_layer(&index, &mut writer, &fields, Layer::Semantic),
            0,
            "unlinking LESSONS.md must retire the lesson from the live index; \
             leaving it is the AILAB-205 hole AILAB-699 closes"
        );
        assert_eq!(
            count_layer(&index, &mut writer, &fields, Layer::Episodic),
            2,
            "episodic cluster mates must survive the layer delete"
        );
    }

    /// DMD-145: every section of a several-cluster LESSONS.md is indexed, each
    /// lesson under its own cluster key, and the pass record names the section
    /// that skipped a lesson.
    #[test]
    fn semantic_pass_indexes_every_section() {
        let dir = unique_tmpdir("sem-sections");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let eh = make_event_id('0');
        let fmt = make_event_id('1');
        prime_jsonl(
            &dir,
            &[
                sample_learning(eh.clone(), "rust::eh", "unwrap panicked"),
                sample_learning(fmt.clone(), "go::fmt", "gofmt was not run"),
            ],
        );
        let section =
            |key: &str, lessons: Vec<crate::lessons::Lesson>| crate::lessons::LessonsFile {
                last_updated: DateTime::parse_from_rfc3339("2026-05-20T00:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
                prompt_version: "dream-cycle/v1.1@2026-05-13".to_string(),
                cluster_key: key.to_string(),
                citations: Vec::new(),
                lessons,
            };
        std::fs::create_dir_all(agent_root.semantic_dir()).unwrap();
        crate::lessons::write_lessons_doc(
            &agent_root.lessons_md(),
            &crate::lessons::LessonsDoc {
                sections: vec![
                    section(
                        "rust::eh",
                        vec![lesson(eh.as_str(), "prefer ? over unwrap")],
                    ),
                    section("go::fmt", vec![lesson(fmt.as_str(), "run gofmt on save")]),
                    section(
                        "py::io",
                        vec![lesson(make_event_id('9').as_str(), "not in the log")],
                    ),
                ],
            },
        )
        .unwrap();
        let (index, mut writer, fields) = ram_writer();

        let outcome = index_semantic_lessons(&mut writer, &fields, &agent_root).expect("pass ok");
        assert_eq!(
            outcome,
            SemanticPassOutcome {
                indexed: 2,
                skipped: 1,
                touched: true,
            }
        );
        assert_eq!(
            count_layer(&index, &mut writer, &fields, Layer::Semantic),
            2
        );
        let record = read_semantic_pass_record(&agent_root)
            .expect("record reads")
            .expect("record written");
        assert_eq!(record.cluster_key, "py::io");
        assert_eq!(record.indexed, 2);
    }

    #[test]
    fn semantic_pass_is_untouched_when_lessons_md_is_malformed() {
        let dir = unique_tmpdir("sem-malformed");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.semantic_dir()).unwrap();
        std::fs::write(agent_root.lessons_md(), b"not frontmatter\n").unwrap();
        let (_index, mut writer, fields) = ram_writer();

        let outcome = index_semantic_lessons(&mut writer, &fields, &agent_root).expect("pass ok");
        assert!(
            !outcome.touched,
            "a malformed LESSONS.md must not delete the already-indexed lessons"
        );
        assert_eq!(outcome.indexed, 0);
        assert_eq!(outcome.skipped, 0);
    }

    #[test]
    fn semantic_pass_skips_a_lesson_whose_exemplar_is_absent() {
        let dir = unique_tmpdir("sem-no-exemplar");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let present = make_event_id('0');
        prime_jsonl(
            &dir,
            &[sample_learning(
                present.clone(),
                "rust::eh",
                "borrow checker",
            )],
        );
        write_lessons(
            &agent_root,
            "rust::eh",
            vec![
                lesson(present.as_str(), "prefer ? over unwrap"),
                lesson("evt_01ARZ3NDEKTSV4RRFFQ69G5FZZ", "orphaned lesson"),
            ],
        );
        let (_index, mut writer, fields) = ram_writer();

        let outcome = index_semantic_lessons(&mut writer, &fields, &agent_root).expect("pass ok");
        assert_eq!(outcome.indexed, 1);
        assert_eq!(
            outcome.skipped, 1,
            "a lesson with no exemplar has no pain/importance to inherit and \
             must be skipped, not indexed at score 0.0"
        );
        assert!(outcome.touched);
    }

    /// Commit `writer` and pull `timestamp_sec` off every document in an in-RAM
    /// index, via the same fast field the salience collector reads.
    fn read_timestamps(index: &Index, writer: &mut IndexWriter<TantivyDocument>) -> Vec<u64> {
        writer.commit().unwrap();
        let reader = index.reader().unwrap();
        reader.reload().unwrap();
        let searcher = reader.searcher();
        let mut out = Vec::new();
        for segment in searcher.segment_readers() {
            let ts = segment
                .fast_fields()
                .u64(crate::index::TIMESTAMP_SEC_FIELD)
                .unwrap()
                .first_or_default_col(0);
            for doc in segment.doc_ids_alive() {
                out.push(ts.get_val(doc));
            }
        }
        out
    }

    #[test]
    fn semantic_doc_timestamp_is_the_consolidation_time() {
        let dir = unique_tmpdir("sem-timestamp");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let id = make_event_id('0');
        prime_jsonl(&dir, &[sample_learning(id.clone(), "rust::eh", "exemplar")]);
        // `write_lessons` stamps last_updated = 2026-05-20T00:00:00Z, six days
        // after `sample_learning`'s 2026-05-14T08:00:00Z timestamp.
        write_lessons(
            &agent_root,
            "rust::eh",
            vec![lesson(id.as_str(), "prefer ? over unwrap")],
        );
        let exemplar_sec = DateTime::parse_from_rfc3339("2026-05-14T08:00:00Z")
            .unwrap()
            .timestamp() as u64;
        let consolidated_sec = DateTime::parse_from_rfc3339("2026-05-20T00:00:00Z")
            .unwrap()
            .timestamp() as u64;
        let (index, mut writer, fields) = ram_writer();

        index_semantic_lessons(&mut writer, &fields, &agent_root).expect("pass ok");

        let timestamps = read_timestamps(&index, &mut writer);
        assert_eq!(timestamps.len(), 1);
        assert_eq!(
            timestamps[0], consolidated_sec,
            "recency asks how stale the claim is; for a lesson that is when \
             consolidation last re-affirmed it"
        );
        assert_ne!(
            timestamps[0], exemplar_sec,
            "inheriting the exemplar's timestamp buries the lesson under \
             exp(-age/14)"
        );
    }

    #[test]
    fn semantic_pass_reports_indexed_count_for_a_full_file() {
        let dir = unique_tmpdir("sem-full");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let a = make_event_id('0');
        let b = make_event_id('1');
        prime_jsonl(
            &dir,
            &[
                sample_learning(a.clone(), "rust::eh", "one"),
                sample_learning(b.clone(), "rust::eh::unwrap", "two"),
            ],
        );
        write_lessons(
            &agent_root,
            "rust::eh",
            vec![
                lesson(a.as_str(), "lesson one"),
                lesson(b.as_str(), "lesson two"),
            ],
        );
        let (_index, mut writer, fields) = ram_writer();

        let outcome = index_semantic_lessons(&mut writer, &fields, &agent_root).expect("pass ok");
        assert_eq!(
            outcome,
            SemanticPassOutcome {
                indexed: 2,
                skipped: 0,
                touched: true
            }
        );
    }

    // AILAB-700 — the `.dreamd/semantic_pass.json` channel from the pass to
    // `dreamd doctor`.

    /// A `SemanticPassRecord` naming one skipped lesson, for the tests that
    /// need a *prior* report on disk to prove a path did or did not clear it.
    fn stale_record() -> SemanticPassRecord {
        SemanticPassRecord {
            skipped_lesson_ids: vec!["evt_01ARZ3NDEKTSV4RRFFQ69G5FZZ".to_string()],
            cluster_key: "rust::eh".to_string(),
            indexed: 3,
        }
    }

    #[test]
    fn semantic_pass_records_the_skipped_lesson_for_doctor() {
        let dir = unique_tmpdir("sem-sidecar-skip");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let present = make_event_id('0');
        let orphan = "evt_01ARZ3NDEKTSV4RRFFQ69G5FZZ";
        prime_jsonl(
            &dir,
            &[sample_learning(
                present.clone(),
                "rust::eh",
                "borrow checker",
            )],
        );
        write_lessons(
            &agent_root,
            "rust::eh",
            vec![
                lesson(present.as_str(), "prefer ? over unwrap"),
                lesson(orphan, "orphaned lesson"),
            ],
        );
        let (_index, mut writer, fields) = ram_writer();

        index_semantic_lessons(&mut writer, &fields, &agent_root).expect("pass ok");

        let record = read_semantic_pass_record(&agent_root)
            .expect("read sidecar")
            .expect("a pass over a real LESSONS.md must leave a report");
        assert_eq!(
            record,
            SemanticPassRecord {
                skipped_lesson_ids: vec![orphan.to_string()],
                cluster_key: "rust::eh".to_string(),
                indexed: 1,
            },
            "doctor needs the lesson id and its cluster to name the condition; \
             the count alone cannot be acted on"
        );
    }

    #[test]
    fn semantic_pass_clears_the_record_when_every_exemplar_resolves() {
        let dir = unique_tmpdir("sem-sidecar-clean");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        let a = make_event_id('0');
        let b = make_event_id('1');
        prime_jsonl(
            &dir,
            &[
                sample_learning(a.clone(), "rust::eh", "one"),
                sample_learning(b.clone(), "rust::eh::unwrap", "two"),
            ],
        );
        write_lessons(
            &agent_root,
            "rust::eh",
            vec![
                lesson(a.as_str(), "lesson one"),
                lesson(b.as_str(), "lesson two"),
            ],
        );
        // A prior pass reported a skip; this one must overwrite it.
        write_semantic_pass_record(&agent_root, &stale_record());
        let (_index, mut writer, fields) = ram_writer();

        index_semantic_lessons(&mut writer, &fields, &agent_root).expect("pass ok");

        let record = read_semantic_pass_record(&agent_root)
            .expect("read sidecar")
            .expect("report present");
        assert!(
            record.skipped_lesson_ids.is_empty(),
            "writing on the zero-skip path is load-bearing: a restored exemplar \
             must stop doctor reporting yesterday's skip, forever otherwise; \
             got: {record:?}"
        );
        assert_eq!(record.indexed, 2);
    }

    #[test]
    fn semantic_pass_clears_the_record_when_lessons_md_is_missing() {
        let dir = unique_tmpdir("sem-sidecar-missing");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        write_semantic_pass_record(&agent_root, &stale_record());
        let (_index, mut writer, fields) = ram_writer();

        index_semantic_lessons(&mut writer, &fields, &agent_root).expect("pass ok");

        let record = read_semantic_pass_record(&agent_root)
            .expect("read sidecar")
            .expect("report present");
        assert_eq!(
            record,
            SemanticPassRecord::default(),
            "AILAB-699 retirement removes the lessons themselves, so there is \
             nothing left that could not be indexed"
        );
    }

    #[test]
    fn semantic_pass_leaves_the_record_alone_when_lessons_md_is_malformed() {
        let dir = unique_tmpdir("sem-sidecar-malformed");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.semantic_dir()).unwrap();
        std::fs::write(agent_root.lessons_md(), b"not frontmatter\n").unwrap();
        write_semantic_pass_record(&agent_root, &stale_record());
        let (_index, mut writer, fields) = ram_writer();

        index_semantic_lessons(&mut writer, &fields, &agent_root).expect("pass ok");

        let record = read_semantic_pass_record(&agent_root)
            .expect("read sidecar")
            .expect("report present");
        assert_eq!(
            record,
            stale_record(),
            "a malformed file leaves the index untouched, so the prior report \
             is still the truth about what is in it — overwriting it here would \
             claim a clean pass that never happened"
        );
    }

    // ── BZR-1437: every commit reloads the recall reader ────────────────────

    /// Open `agent_root`'s index with an empty log already in place, so writing
    /// the log later grows the same file and no tick sees it replaced.
    fn open_over_an_empty_log(
        agent_root: &AgentRoot,
        lock: &WriterLock,
        cadence: Duration,
    ) -> TantivyIndexHandle {
        std::fs::write(agent_root.episodic_jsonl(), b"").unwrap();
        TantivyIndexHandle::open(agent_root, lock, cadence).expect("open")
    }

    /// Write `learning` to the log, then hand it to the indexer, as the
    /// coordinator does.
    async fn append_through_the_indexer(
        dir: &Path,
        handle: &TantivyIndexHandle,
        learning: AgentLearning,
    ) {
        prime_jsonl(dir, std::slice::from_ref(&learning));
        handle
            .sender()
            .send(IndexerMsg::Append {
                event_id: learning.id.clone(),
                learning,
            })
            .await
            .expect("send append");
    }

    /// A cadence commit is visible through the handle's reader as soon as the
    /// commit mark covers it. Nothing calls `reload()`.
    #[tokio::test]
    async fn a_cadence_commit_reloads_the_recall_reader() {
        let dir = unique_tmpdir("bzr1437-cadence-reload");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();
        let lock = writer_lock(&agent_root);
        let handle = open_over_an_empty_log(&agent_root, &lock, Duration::from_millis(100));

        let learning = sample_learning(make_event_id('1'), "rust::bzr1437", "cadence reload");
        append_through_the_indexer(&dir, &handle, learning).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.commit_mark().committed_appends < 1 {
            assert!(Instant::now() < deadline, "no cadence commit within 5 s");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(
            handle.reader().searcher().num_docs(),
            1,
            "the commit mark is published after the reload"
        );
        handle.shutdown().await.expect("shutdown");
    }

    /// A persist step that fails after the Tantivy commit (here at
    /// `failpoint-after-commit`, before the ledger) still leaves the commit
    /// visible through the handle's reader.
    #[tokio::test]
    async fn a_failed_ledger_append_still_reloads_the_recall_reader() {
        let dir = unique_tmpdir("bzr1437-failed-persist-reload");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();
        let lock = writer_lock(&agent_root);
        let handle = open_over_an_empty_log(&agent_root, &lock, Duration::from_secs(3600));

        let failpoint = agent_root.dreamd_dir().join("failpoint-after-commit");
        std::fs::write(&failpoint, b"").unwrap();
        let learning = sample_learning(make_event_id('2'), "rust::bzr1437", "failed persist");
        append_through_the_indexer(&dir, &handle, learning).await;
        let err = flush(&handle).await.expect_err("the persist step fails");
        std::fs::remove_file(&failpoint).unwrap();

        assert!(
            format!("{err:?}").contains("failpoint-after-commit"),
            "the failure is the failpoint's: {err:?}"
        );
        assert_eq!(
            handle.reader().searcher().num_docs(),
            1,
            "Tantivy committed, so the reader sees the doc"
        );
        handle.shutdown().await.expect("shutdown");
    }

    /// A flusher over `tx`, for an index whose mark says `committed_appends`.
    fn flusher_over(tx: mpsc::Sender<IndexerMsg>, committed_appends: u64) -> RecallFlusher {
        RecallFlusher {
            indexer: tx,
            committed: Arc::new(Mutex::new(CommitMark {
                committed_appends,
                ..CommitMark::default()
            })),
        }
    }

    /// R1: with every counted append committed, nothing is sent.
    #[tokio::test]
    async fn commit_pending_sends_nothing_when_nothing_is_pending() {
        let (tx, mut rx) = mpsc::channel(4);
        let flusher = flusher_over(tx, 3);

        for appended in [0, 3] {
            let outcome = flusher.commit_pending(appended).await;
            assert!(
                matches!(outcome, RecallFlush::NothingPending),
                "appended {appended}, committed 3: {outcome:?}"
            );
        }
        assert!(rx.try_recv().is_err(), "no request reached the indexer");
    }

    /// With an append pending, the indexer commits it, and the handle's reader
    /// sees it with no reload by the caller.
    #[tokio::test]
    async fn commit_pending_commits_and_reloads() {
        let dir = unique_tmpdir("bzr1437-commit-pending");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();
        let lock = writer_lock(&agent_root);
        let handle = open_over_an_empty_log(&agent_root, &lock, Duration::from_secs(3600));

        let learning = sample_learning(make_event_id('3'), "rust::bzr1437", "commit pending");
        append_through_the_indexer(&dir, &handle, learning).await;
        let outcome = handle.recall_flusher().commit_pending(1).await;

        assert!(matches!(outcome, RecallFlush::Committed), "{outcome:?}");
        assert_eq!(handle.reader().searcher().num_docs(), 1);
        assert_eq!(handle.commit_mark().committed_appends, 1);
        handle.shutdown().await.expect("shutdown");
    }

    /// R2: an indexer that takes the request and never answers, or a channel
    /// so full the request cannot be sent, ends the wait at the limit.
    #[tokio::test]
    async fn commit_pending_gives_up_at_the_limit() {
        let limit = Duration::from_millis(200);

        // The indexer holds the request and never acks it.
        let (tx, _held) = mpsc::channel(1);
        let started = Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            flusher_over(tx, 0).commit_pending_within(1, limit),
        )
        .await
        .expect("the wait must end on its own");
        assert!(matches!(outcome, RecallFlush::TimedOut), "{outcome:?}");
        assert!(started.elapsed() >= limit, "{:?}", started.elapsed());

        // The channel is full, so the send itself waits.
        let (tx, _held) = mpsc::channel(1);
        let (ack, _ack_rx) = oneshot::channel();
        tx.try_send(IndexerMsg::Flush { ack })
            .expect("fill the channel");
        let started = Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            flusher_over(tx, 0).commit_pending_within(1, limit),
        )
        .await
        .expect("a full channel must not hold the wait past its limit");
        assert!(matches!(outcome, RecallFlush::TimedOut), "{outcome:?}");
        assert!(started.elapsed() >= limit, "{:?}", started.elapsed());
    }

    /// A gone indexer ends the wait at once: a closed channel, or an indexer
    /// that drops the ack.
    #[tokio::test]
    async fn commit_pending_reports_a_gone_indexer() {
        let limit = Duration::from_secs(5);

        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let started = Instant::now();
        let outcome = flusher_over(tx, 0).commit_pending_within(1, limit).await;
        assert!(matches!(outcome, RecallFlush::IndexerGone), "{outcome:?}");
        assert!(started.elapsed() < limit, "{:?}", started.elapsed());

        let (tx, mut rx) = mpsc::channel::<IndexerMsg>(1);
        tokio::spawn(async move { drop(rx.recv().await) });
        let started = Instant::now();
        let outcome = flusher_over(tx, 0).commit_pending_within(1, limit).await;
        assert!(matches!(outcome, RecallFlush::IndexerGone), "{outcome:?}");
        assert!(started.elapsed() < limit, "{:?}", started.elapsed());
    }

    // ── DRM-51: a stale indexer writes nothing into a new store ─────────────

    /// A cadence that never ticks within a test.
    #[cfg(unix)]
    const HOUR: Duration = Duration::from_secs(3600);

    /// The files tantivy 0.27 creates for a segment when its writer takes the
    /// segment's first document, before any commit (DRM-51 fact 6).
    #[cfg(unix)]
    const SEGMENT_EXTENSIONS: [&str; 6] = ["fast", "fieldnorm", "idx", "pos", "store", "term"];

    /// What `git clean -fdX` does to `agent_root`'s store, then a new writer's
    /// lock and a new index under it.
    #[cfg(unix)]
    fn replace_store_and_reopen(agent_root: &AgentRoot) -> (WriterLock, TantivyIndexHandle) {
        std::fs::remove_dir_all(agent_root.dreamd_dir()).expect("remove .agent/.dreamd/");
        let lock = WriterLock::acquire(agent_root, WriterKind::Dream)
            .expect("the new store's lock is free");
        let handle = TantivyIndexHandle::open(agent_root, &lock, HOUR).expect("open the new index");
        (lock, handle)
    }

    /// Every file under `index/`, by name, with its bytes.
    #[cfg(unix)]
    fn index_files(agent_root: &AgentRoot) -> std::collections::BTreeMap<String, Vec<u8>> {
        let index_dir = agent_root.dreamd_dir().join(INDEX_DIR_NAME);
        std::fs::read_dir(&index_dir)
            .expect("read index/")
            .map(|entry| {
                let path = entry.expect("index/ entry").path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                (name, std::fs::read(&path).expect("read an index file"))
            })
            .collect()
    }

    /// Wait until `index/` holds every [`SEGMENT_EXTENSIONS`] file: the
    /// indexer took a document and tantivy opened its segment.
    #[cfg(unix)]
    async fn wait_for_segment_files(agent_root: &AgentRoot) {
        let index_dir = agent_root.dreamd_dir().join(INDEX_DIR_NAME);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let extensions: std::collections::BTreeSet<String> = std::fs::read_dir(&index_dir)
                .expect("read index/")
                .filter_map(|entry| {
                    let path = entry.ok()?.path();
                    Some(path.extension()?.to_string_lossy().into_owned())
                })
                .collect();
            if SEGMENT_EXTENSIONS
                .iter()
                .all(|ext| extensions.contains(*ext))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no segment files within 10 s; index/ has {extensions:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// DRM-51 test 12: an indexer that took a document before its store was
    /// replaced does not commit it. A commit would write `meta.json` into the
    /// new store's `index/`, naming segments that dir lacks, and the next open
    /// would fail. Only `meta.json` is compared: the old writer can still
    /// finalize a segment it opened before the replace (spec §8 H4).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stale_indexer_commits_nothing_into_a_new_index() {
        let dir = unique_tmpdir("drm51-stale-commit");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();
        let old_lock = writer_lock(&agent_root);
        let old = open_over_an_empty_log(&agent_root, &old_lock, HOUR);
        let learning = sample_learning(make_event_id('1'), "rust::drm51", "taken before the clean");
        append_through_the_indexer(&dir, &old, learning).await;
        wait_for_segment_files(&agent_root).await;

        let (_new_lock, new) = replace_store_and_reopen(&agent_root);
        let meta_path = agent_root
            .dreamd_dir()
            .join(INDEX_DIR_NAME)
            .join("meta.json");
        let meta = std::fs::read(&meta_path).expect("the new index's meta.json");

        let flushed = flush(&old).await;
        assert!(
            matches!(flushed, Err(IndexError::StoreReplaced(_))),
            "got {flushed:?}"
        );
        assert!(old.check_store().is_err());
        assert!(new.check_store().is_ok());
        assert_eq!(
            std::fs::read(&meta_path).unwrap(),
            meta,
            "the stale flush must not rewrite the new meta.json"
        );
        old.shutdown().await.expect("shutdown the old handle");
        assert_eq!(
            std::fs::read(&meta_path).unwrap(),
            meta,
            "the stale shutdown must not rewrite the new meta.json"
        );
        new.shutdown().await.expect("shutdown the new handle");
    }

    /// DRM-51 test 12b: the indexer adds no document once its store was
    /// replaced. The old writer has no open segment (its one document was
    /// committed before the clean), so a document it took would start a new
    /// segment, whose files tantivy creates at once in the new store's
    /// `index/` (fact 6).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stale_indexer_adds_no_document_after_the_store_is_replaced() {
        let dir = unique_tmpdir("drm51-stale-add");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();
        let old_lock = writer_lock(&agent_root);
        let old = open_over_an_empty_log(&agent_root, &old_lock, HOUR);
        let first = sample_learning(
            make_event_id('1'),
            "rust::drm51",
            "committed before the clean",
        );
        append_through_the_indexer(&dir, &old, first).await;
        flush(&old)
            .await
            .expect("the first append commits before the clean");

        let (_new_lock, new) = replace_store_and_reopen(&agent_root);
        let snapshot = index_files(&agent_root);
        let second = sample_learning(make_event_id('2'), "rust::drm51", "sent after the clean");
        append_through_the_indexer(&dir, &old, second).await;
        // Joins the indexer task, which drops the writer and joins tantivy's
        // indexing threads.
        old.shutdown().await.expect("shutdown the old handle");

        assert_eq!(
            index_files(&agent_root),
            snapshot,
            "the stale indexer must write nothing into the new index/"
        );
        new.shutdown().await.expect("shutdown the new handle");
    }

    /// DRM-51 test 13: neither the coverage pass nor the lesson pass runs on a
    /// store this process no longer holds, though the log and `LESSONS.md`
    /// hold documents the old index has never seen.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stale_indexer_runs_no_coverage_or_lesson_pass() {
        let dir = unique_tmpdir("drm51-stale-passes");
        let _g = DirGuard(dir.clone());
        let agent_root = AgentRoot::new(&dir);
        std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();
        let old_lock = writer_lock(&agent_root);
        let old = open_over_an_empty_log(&agent_root, &old_lock, HOUR);

        let (_new_lock, new) = replace_store_and_reopen(&agent_root);
        let snapshot = index_files(&agent_root);
        seed_quokka_store(&dir, &agent_root);

        let resynced = old.resync().await;
        assert!(
            matches!(resynced, Err(IndexError::StoreReplaced(_))),
            "got {resynced:?}"
        );
        let lessons = old.index_semantic_lessons(agent_root.clone()).await;
        assert!(
            matches!(lessons, Err(IndexError::StoreReplaced(_))),
            "got {lessons:?}"
        );
        old.shutdown().await.expect("shutdown the old handle");

        assert_eq!(
            index_files(&agent_root),
            snapshot,
            "the stale indexer must write nothing into the new index/"
        );
        new.shutdown().await.expect("shutdown the new handle");
    }
}

/// The pinned Tantivy keeps a segment file that is still mapped. Where
/// Windows refuses to delete a mapped file, garbage collection retries later,
/// and the index directory holds the file until the mapping is dropped.
/// Where Windows deletes it with POSIX semantics (current runners), the name
/// goes at once. Either way garbage collection does not fail, the mapping
/// still reads, and the file is gone once the mapping is dropped.
/// `dreamd doctor --repair` removes the directory only after the daemon
/// (the process that holds the mappings) has stopped.
#[cfg(windows)]
#[test]
fn windows_mmapped_segment_file_survives_gc_until_unmap() {
    use std::collections::HashSet;
    use std::io::Write;

    use tantivy::directory::{ManagedDirectory, MmapDirectory, TerminatingWrite};
    use tantivy::Directory;

    let dir = tempfile::tempdir().unwrap();
    let path = std::path::Path::new("segment_file");
    let mmap = MmapDirectory::open(dir.path()).unwrap();
    let mut managed = ManagedDirectory::wrap(Box::new(mmap)).unwrap();
    let mut write = managed.open_write(path).unwrap();
    write.write_all(&[1, 2, 3]).unwrap();
    write.terminate().unwrap();

    let mapped = managed.open_read(path).unwrap();
    let living = HashSet::new();
    managed.garbage_collect(|| living.clone()).unwrap();
    assert_eq!(
        mapped.read_bytes().unwrap().as_slice(),
        &[1, 2, 3],
        "the mapping still reads after garbage collection"
    );
    drop(mapped);
    managed.garbage_collect(|| living).unwrap();
    assert!(
        !managed.exists(path).unwrap(),
        "the file goes once the mapping is dropped"
    );
}

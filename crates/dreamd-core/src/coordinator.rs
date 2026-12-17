//! `MemoryCoordinator` — the single mutable owner of the episodic JSONL in a
//! process that holds the project writer lock.
//!
//! Inside that process, every append to `AGENT_LEARNINGS.jsonl` flows through
//! one tokio task. The actor is the mutex: `&mut self` on
//! [`MemoryCoordinator::run`] is the exclusivity guarantee, so the file is not
//! wrapped in a `Mutex`; there is no other handle to it.
//!
//! The durability protocol (WEG-7):
//!   - daemon-minted `EventId` (ULID, `evt_` + 26 Crockford chars),
//!   - a hard reject for serialized lines over [`MAX_LEARNING_LINE_BYTES`],
//!     with no sidecar,
//!   - idempotency LRU keyed by (canonical AgentRoot path, client_dedup_key,
//!     learning fingerprint), so a key dedups only a retry of the same
//!     learning (DRM-106); it is in memory, so a restart or an idle
//!     eviction of the coordinator forgets every key,
//!   - open-time recovery ([`episodic::recover`]), so a torn final line does
//!     not poison later appends.
//!
//! The file writes are blocking `std::io` calls on purpose. The actor model
//! already serializes mutations, so blocking the runtime task is acceptable
//! until benchmarks demand otherwise. Do not swap in `tokio::fs` or
//! `spawn_blocking` without re-reading `docs/architecture/durability.md`.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use dreamd_protocol::{AgentLearning, EventId, RECORD_SCHEMA_VERSION};
use lru::LruCache;
use tokio::sync::{mpsc, oneshot};

use crate::consolidation::{ComposedBodies, SelectedLesson};
use crate::decay::DecayResult;
use crate::dream_cycle::{self, DreamCycleError};
use crate::episodic::{self, EpisodicError, RawLine};
use crate::id_minter::IdMinter;
use crate::labels::{AppendEvidence, LabelLog};
use crate::layout::AgentRoot;
use crate::provenance::Ledger;
use crate::server::index_freshness::AppendMark;
use crate::writer_lock::StoreReplaced;

/// Hard cap on one serialized JSONL line, re-exported from [`crate::episodic`],
/// which owns the line format. The HTTP handler maps a breach to 413.
pub use crate::episodic::MAX_LEARNING_LINE_BYTES;

const IDEMPOTENCY_CAPACITY: usize = 1024;

/// Cached outcome for an idempotent retry — both fields are returned verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IdempotencyEntry {
    id: EventId,
    timestamp: DateTime<Utc>,
}

/// The outcome of a successful coordinator append. Returned via the oneshot
/// channel so the HTTP handler can include `deduplicated` in the response body.
#[derive(Debug, PartialEq, Eq)]
pub struct AppendOutcome {
    pub id: EventId,
    /// Daemon-minted UTC timestamp stamped at durable write (or cached on dedup hit).
    pub timestamp: DateTime<Utc>,
    /// `true` when the idempotency LRU returned a cached `EventId` instead of
    /// performing a new write.
    pub deduplicated: bool,
}

/// Errors surfaced by the coordinator back to API handlers.
#[derive(Debug, thiserror::Error)]
pub enum CoordinatorError {
    /// Reading, writing or reopening the episodic log failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A learning could not be serialized as a JSONL line.
    #[error("Serialize error: {0}")]
    Serialize(#[from] serde_json::Error),
    /// Serialized line exceeds [`MAX_LEARNING_LINE_BYTES`] — caller should
    /// map to HTTP 413.
    #[error("payload too large: {size} bytes exceeds {max} byte limit")]
    PayloadTooLarge { size: usize, max: usize },
    /// A dream cycle could not be prepared or committed
    /// ([`MemoryCoordinatorMsg::PrepareCycle`] /
    /// [`MemoryCoordinatorMsg::CommitCycle`], WEG-271). Carries the underlying
    /// error's display string — caller maps to HTTP 500.
    #[error("dream cycle: {0}")]
    DreamCycle(String),
    /// `PrepareCycle` refused: another cycle's ticket is alive, or `state.json`
    /// says `in_progress`. Caller maps to HTTP 409.
    #[error("dream cycle in progress")]
    CycleInProgress,
    /// The store was replaced under this coordinator's writer lock (DRM-51).
    /// Nothing was written.
    #[error("{0}")]
    StoreReplaced(#[from] StoreReplaced),
}

impl From<EpisodicError> for CoordinatorError {
    fn from(e: EpisodicError) -> Self {
        match e {
            EpisodicError::Io(io) => CoordinatorError::Io(io),
            EpisodicError::Serialize(je) => CoordinatorError::Serialize(je),
            EpisodicError::PayloadTooLarge { size, max } => {
                CoordinatorError::PayloadTooLarge { size, max }
            }
        }
    }
}

/// Messages accepted by the coordinator actor.
///
/// `#[non_exhaustive]` lets a variant be added without breaking downstream
/// `match` arms. Recall does not go through the coordinator; it reads the
/// index.
#[derive(Debug)]
#[non_exhaustive]
pub enum MemoryCoordinatorMsg {
    /// Append a learning to the JSONL. The coordinator mints the `EventId`
    /// (any `id` on the inbound `learning` is overwritten) and the response
    /// fires after `sync_data` returns — i.e., the bytes are durable on
    /// disk. The returned `EventId` is the daemon-assigned id.
    ///
    /// `client_dedup_key` enables idempotent retries: if a previous request
    /// with the same key (under the same AgentRoot) succeeded, the cached
    /// `EventId` is returned without performing a second write.
    ///
    /// `evidence` is what the receiver observed about the write (DMD-250):
    /// the channel, the project token, the caller's `trust_cap` and
    /// `content_origin`. A coordinator opened under the writer lock records
    /// it as one line of `provenance/labels.jsonl` after the event is
    /// durable. It never refuses the append.
    AppendLearning {
        learning: AgentLearning,
        client_dedup_key: Option<String>,
        evidence: AppendEvidence,
        response_tx: oneshot::Sender<Result<AppendOutcome, CoordinatorError>>,
    },
    /// Start a dream cycle (BZR-1241): read the log once, select up to
    /// `max_lessons` lessons (DMD-145), and keep both until `CommitCycle`. The caller composes the body with no actor
    /// involved, so appends keep landing during the model call. Refused with
    /// [`CoordinatorError::CycleInProgress`] while another cycle's ticket is alive
    /// or `state.json` says `in_progress`.
    ///
    /// `now_sec` is supplied by the caller (the HTTP handler) so the cycle stays
    /// wall-clock-free and deterministic in tests. The commit plans with the
    /// same value, so one cycle has one clock.
    PrepareCycle {
        now_sec: i64,
        /// The most lessons the cycle writes; the commit plans with the same.
        max_lessons: usize,
        response_tx: oneshot::Sender<Result<PreparedCycle, CoordinatorError>>,
    },
    /// Finish the cycle `ticket` names: plan over the lines Prepare read plus
    /// everything appended since, stage, commit, then reopen the append fd on
    /// every exit path (WEG-271).
    ///
    /// The commit can replace `AGENT_LEARNINGS.jsonl` by rename (the plan's
    /// pins or decay prune), which orphans the coordinator's long-lived fd.
    /// Committing in the actor lets it reopen `self.file` so subsequent appends
    /// land on the live inode.
    CommitCycle {
        ticket: CycleTicket,
        cycle_date: String,
        /// The bodies composed for the prepared selection. A body for a
        /// cluster Prepare did not select is dropped.
        bodies: ComposedBodies,
        /// The cycle keeps `LESSONS.md` as it is (DRM-115): the start check
        /// found bytes no cycle wrote. Passed to the plan, not re-checked here.
        held: bool,
        response_tx: oneshot::Sender<Result<DecayResult, CoordinatorError>>,
    },
    /// Gracefully drain the channel and exit the run loop.
    Shutdown { response_tx: oneshot::Sender<()> },
}

/// What `PrepareCycle` returns.
#[derive(Debug)]
pub struct PreparedCycle {
    /// The lessons to compose for, top first. Empty: nothing promotes.
    pub selected: Vec<SelectedLesson>,
    /// Hand it back in `CommitCycle`. Dropping it abandons the cycle.
    pub ticket: CycleTicket,
}

/// A prepared cycle that is still wanted. The coordinator keeps a `Weak` of
/// the lease: while a ticket is alive a second `PrepareCycle` is refused, and
/// once it drops (a crashed or canceled caller) the next one goes ahead.
#[derive(Debug)]
pub struct CycleTicket {
    id: u64,
    _lease: Arc<()>,
}

/// The cycle between `PrepareCycle` and `CommitCycle`.
struct OpenCycle {
    id: u64,
    lease: Weak<()>,
    now_sec: i64,
    raw: Vec<RawLine>,
    max_lessons: usize,
    /// The clusters Prepare selected: the ones a body may be composed for.
    composed_for: Vec<String>,
    /// The identity and `outside_changes` the lines were read under. `None`
    /// when the read did not match `identity` (BZR-1241).
    read_under: Option<(LogIdentity, u64)>,
}

/// Single mutable owner of `AGENT_LEARNINGS.jsonl`.
pub struct MemoryCoordinator {
    file: File,
    /// Path to `AGENT_LEARNINGS.jsonl`. Needed to reopen `file` after a dream
    /// cycle, or anything else, replaces the file (WEG-271).
    jsonl_path: PathBuf,
    /// Issues this coordinator's event ids; seeded from the log at open.
    minter: IdMinter,
    /// Device and inode on Unix, volume serial and file index on Windows, plus
    /// the length of the file `file` writes, as of its last write. Compared
    /// with the path after every append, before every append on Unix, and
    /// before a dream cycle reads the log.
    identity: LogIdentity,
    /// The project root this coordinator owns. The dream cycle (consolidation +
    /// decay) runs against this root. Distinct from `agent_root_key`, which is
    /// canonicalized for idempotency keying; do not use the key for the cycle.
    agent_root: AgentRoot,
    /// The project writer lock's ledger appender. `None` from `open_at`, which
    /// holds no lock; such a coordinator refuses to run a dream cycle.
    ledger: Option<Ledger>,
    /// The trust label evidence appender (DMD-250). `None` from `open_at`,
    /// which holds no lock: such a coordinator records no labels.
    labels: Option<LabelLog>,
    /// The check of registered-client MACs (DMD-253). Set with `labels`.
    clients: Option<crate::clients::ClientVerifier>,
    rx: mpsc::Receiver<MemoryCoordinatorMsg>,
    /// Canonicalized AgentRoot path — the first part of the idempotency LRU
    /// key. Falls back to the un-canonicalized path if canonicalization fails
    /// (e.g., in tests against not-yet-created scratch dirs).
    agent_root_key: PathBuf,
    /// `(agent_root_key, client_dedup_key, learning_fingerprint)` → the first
    /// write's id and timestamp. The same key with a different learning is a
    /// different entry, so it is written (DRM-106). In memory only.
    idempotency: LruCache<(PathBuf, String, u64), IdempotencyEntry>,
    /// Optional hand-off to the per-project Tantivy indexer task (WEG-42).
    /// `None` means "no indexer wired, append only" (existing tests). The
    /// hand-off awaits `send`, so a full channel backpressures this actor
    /// rather than shedding an update; a closed channel logs `warn!` once and
    /// drops the sender.
    indexer_tx: Option<mpsc::Sender<crate::server::tantivy_handle::IndexerMsg>>,
    /// Set when the log changed outside this coordinator; the next append
    /// sends `IndexerMsg::Resync` after its own `Append` (BZR-1236). The send
    /// itself runs only when an indexer is wired.
    resync_pending: bool,
    /// The dream cycle between `PrepareCycle` and `CommitCycle` (BZR-1241).
    open_cycle: Option<OpenCycle>,
    /// The id the next `PrepareCycle` gives its ticket.
    next_cycle_id: u64,
    /// How many times the log changed outside this coordinator. A cycle whose
    /// lines were read under an older count re-reads the log at commit.
    outside_changes: u64,
    /// The log's largest id and this coordinator's append count, shared with
    /// its `Supervisor` for `/health` (BZR-1243).
    append_mark: Arc<Mutex<AppendMark>>,
}

impl MemoryCoordinator {
    /// Open the project's JSONL, run open-time recovery, and return a
    /// coordinator ready to receive on `rx`.
    ///
    /// Recovery is [`episodic::recover`]: every `\n`-terminated line stays,
    /// skipped ones included. A final line with no `\n` gets one when it
    /// parses as a record, and is truncated otherwise. Appends go after the
    /// last line that remains.
    ///
    /// `ledger` is the project writer lock's appender (`WriterLock::ledger`);
    /// the dream cycle records its edges through it.
    pub fn open(
        agent_root: &AgentRoot,
        ledger: Ledger,
        rx: mpsc::Receiver<MemoryCoordinatorMsg>,
        indexer_tx: Option<mpsc::Sender<crate::server::tantivy_handle::IndexerMsg>>,
    ) -> std::io::Result<Self> {
        let path = agent_root.episodic_jsonl();
        let mut coordinator = Self::open_at(&path, agent_root.project_root(), rx, indexer_tx)?;
        coordinator.ledger = Some(ledger);
        // DMD-250: give events written before labels existed their `legacy`
        // line, under the lock and before any append. A failure is a
        // warning: those events read as `unknown` until a later open.
        let now_sec = Utc::now().timestamp();
        match crate::labels::migrate_to_legacy(agent_root, now_sec, false) {
            Ok(report) if report.migrated > 0 => tracing::info!(
                migrated = report.migrated,
                "labelled events written before trust labels as legacy"
            ),
            Ok(_) => {}
            Err(e) => tracing::warn!(
                error = %e,
                "could not migrate events written before trust labels"
            ),
        }
        coordinator.labels = Some(LabelLog::new(agent_root.provenance_labels()));
        coordinator.clients = Some(crate::clients::ClientVerifier::load(agent_root));
        Ok(coordinator)
    }

    /// Lower-level constructor used by tests that need to point at a
    /// scratch path independent of the layout module.
    ///
    /// It takes no project writer lock and no ledger, so the coordinator it
    /// returns refuses to run a dream cycle. [`Self::open`] is the production
    /// constructor.
    pub fn open_at(
        jsonl_path: &Path,
        agent_root: &Path,
        rx: mpsc::Receiver<MemoryCoordinatorMsg>,
        indexer_tx: Option<mpsc::Sender<crate::server::tantivy_handle::IndexerMsg>>,
    ) -> std::io::Result<Self> {
        if let Some(parent) = jsonl_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Recovery runs on its own plain read/write fd, closed at the end of
        // this block, before the append fd opens. It only truncates a torn
        // fragment or ends a final record with `\n`.
        let records = {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(jsonl_path)?;
            episodic::recover(&mut file, jsonl_path)?
        };
        let minter = IdMinter::seeded(records.iter().map(|r| &r.id), SystemTime::now());
        let append_mark = Arc::new(Mutex::new(AppendMark {
            tail_id: records.iter().map(|r| &r.id).max().cloned(),
            appended: 0,
        }));
        let file = open_append(jsonl_path)?;
        let identity = LogIdentity::of(jsonl_path)?;

        let agent_root_key =
            std::fs::canonicalize(agent_root).unwrap_or_else(|_| agent_root.to_path_buf());
        let cap = NonZeroUsize::new(IDEMPOTENCY_CAPACITY).expect("non-zero capacity");

        Ok(Self {
            file,
            jsonl_path: jsonl_path.to_path_buf(),
            minter,
            identity,
            agent_root: AgentRoot::new(agent_root),
            ledger: None,
            labels: None,
            clients: None,
            rx,
            agent_root_key,
            idempotency: LruCache::new(cap),
            indexer_tx,
            resync_pending: false,
            open_cycle: None,
            next_cycle_id: 0,
            outside_changes: 0,
            append_mark,
        })
    }

    /// The mark this coordinator keeps, for its `Supervisor` to read
    /// (BZR-1243). Taken before the coordinator is spawned.
    pub fn append_mark_handle(&self) -> Arc<Mutex<AppendMark>> {
        Arc::clone(&self.append_mark)
    }

    /// Run the coordinator loop until `Shutdown` is received (or the
    /// channel closes).
    pub async fn run(mut self) {
        while let Some(msg) = self.rx.recv().await {
            match msg {
                MemoryCoordinatorMsg::AppendLearning {
                    learning,
                    client_dedup_key,
                    evidence,
                    response_tx,
                } => {
                    let result = self
                        .handle_append(learning, client_dedup_key, &evidence)
                        .await;
                    let _ = response_tx.send(result);
                }
                MemoryCoordinatorMsg::PrepareCycle {
                    now_sec,
                    max_lessons,
                    response_tx,
                } => {
                    // A dropped receiver hands the ticket back here, and
                    // dropping it frees the next PrepareCycle.
                    let _ = response_tx.send(self.handle_prepare_cycle(now_sec, max_lessons));
                }
                MemoryCoordinatorMsg::CommitCycle {
                    ticket,
                    cycle_date,
                    bodies,
                    held,
                    response_tx,
                } => {
                    let result = self.handle_commit_cycle(ticket, &cycle_date, bodies, held);
                    let _ = response_tx.send(result);
                }
                MemoryCoordinatorMsg::Shutdown { response_tx } => {
                    self.rx.close();
                    while self.rx.recv().await.is_some() {}
                    let _ = response_tx.send(());
                    break;
                }
            }
        }
    }

    async fn handle_append(
        &mut self,
        mut learning: AgentLearning,
        client_dedup_key: Option<String>,
        evidence: &AppendEvidence,
    ) -> Result<AppendOutcome, CoordinatorError> {
        // DRM-98: an empty or all-whitespace key is no key. As a key, `""` made
        // every later learning that sent it a dedup hit, so none was written.
        // DRM-106: the key names one learning, so the fingerprint of what
        // ingress built is part of it. Taken once, before the placeholders
        // below are overwritten.
        let dedup = client_dedup_key
            .filter(|k| !k.trim().is_empty())
            .map(|key| (key, learning_fingerprint(&learning)));

        // Idempotency lookup before any write. A hit short-circuits to the
        // cached EventId — no second line on disk.
        if let Some((key, fingerprint)) = &dedup {
            let full_key = (self.agent_root_key.clone(), key.clone(), *fingerprint);
            if let Some(cached) = self.idempotency.get(&full_key) {
                return Ok(AppendOutcome {
                    id: cached.id.clone(),
                    timestamp: cached.timestamp,
                    deduplicated: true,
                });
            }
        }

        // DRM-51: a replaced `.agent/.dreamd/` may belong to another writer
        // now. A dedup hit above writes nothing, so it still answers.
        self.check_store()?;

        // A `git checkout` or `merge` under a live daemon replaces the log.
        // Write to the file at the path, not the replaced one.
        //
        // Unix only: this pre-append stat check (BZR-1233) was written when
        // only Unix had a `LogIdentity`. The Windows file id (1.2.0) ungated
        // the rest of this path, Prepare and Commit included, but not this
        // call. On Windows a replace is found after the write, by
        // `confirm_landed`, which appends the line again to the new file.
        #[cfg(unix)]
        self.ensure_live_log()?;

        // One clock read stamps the id and `timestamp`.
        let now = SystemTime::now();
        let event_id = self.minter.next_at(now);
        learning.id = event_id.clone();

        // Server-stamp schema_version on every durable write, so no client
        // can persist its own value (WEG-275). Both ingress paths route
        // through here.
        learning.schema_version = RECORD_SCHEMA_VERSION.to_string();

        // Server-stamp timestamp — same "daemon owns durable fields" rule as `id`.
        let stamped: DateTime<Utc> = now.into();
        learning.timestamp = stamped;

        // skill_action is not re-validated here (ARCHITECTURE.md §9): ingress
        // (`LearnIngress`) is the sole gate; on-disk String accepts legacy
        // dotted keys that the dream cycle treats as opaque single segments.

        // Write protocol (WEG-7): serialize → ensure trailing \n → size
        // check → write_all → sync_data. Delegated to the single durable-write
        // seam `episodic::append` (WEG-378); `PayloadTooLarge` maps to HTTP 413
        // via `From<EpisodicError>`. LRU insert stays below — only after a
        // durable write succeeds.
        let written = episodic::append(&mut self.file, &learning)?;
        self.confirm_landed(&learning, written)?;
        // DMD-250: the event's label evidence, after the event is durable and
        // under the same writer lock. Never refuses the append: a line that
        // cannot be written is a warning, and the event reads as `unknown`.
        if let Some(labels) = self.labels.as_mut() {
            // DMD-253: check the client MAC here, in the one writer, so the
            // counter check sees every append in order. Never refuses.
            let mut evidence = evidence.clone();
            if let (Some(verifier), Some(claim)) =
                (self.clients.as_mut(), evidence.client_claim.as_ref())
            {
                evidence.client = Some(Box::new(verifier.verify(claim)));
            }
            let line = evidence.line(
                event_id.as_str(),
                crate::labels::rfc3339(stamped.timestamp()),
                &learning.source_harness,
            );
            if let Err(e) = labels.append(&line) {
                tracing::warn!(
                    event_id = %event_id.as_str(),
                    error = %e,
                    "could not record the trust label evidence for an event"
                );
            }
        }
        // The line is durable. Ids are strictly increasing, so it is the
        // largest. Counted before the indexer can see it, so `/health` never
        // reads more committed appends than appends.
        {
            let mut mark = self.append_mark.lock().expect("append mark poisoned");
            mark.appended += 1;
            mark.tail_id = Some(event_id.clone());
        }

        // Cache insert only after the durable write succeeds. Inserting
        // before would poison the cache on write failure.
        if let Some((key, fingerprint)) = dedup {
            let full_key = (self.agent_root_key.clone(), key, fingerprint);
            self.idempotency.put(
                full_key,
                IdempotencyEntry {
                    id: event_id.clone(),
                    timestamp: stamped,
                },
            );
        }

        // Hand-off to the indexer task (WEG-42). The send is awaited; see
        // `route_to_indexer` for why, and for the closed-channel rule.
        self.route_to_indexer(&event_id, &learning).await;
        // The log changed outside this coordinator: it may hold ids the index
        // has never seen. Queued behind this append's `Append`.
        if std::mem::take(&mut self.resync_pending) {
            self.send_resync().await;
        }

        Ok(AppendOutcome {
            id: event_id,
            timestamp: stamped,
            deduplicated: false,
        })
    }

    /// BZR-1241: read the log once, select the lessons, and keep both as the
    /// open cycle until `CommitCycle`. No model call: the caller composes.
    ///
    /// Refused while another cycle's ticket is alive, and while `state.json`
    /// says `in_progress`. A cycle that fails before its commit point sets
    /// `failed` itself (BZR-1532), so in this process `in_progress` means a
    /// commit whose roll-forward failed twice: its WAL waits for the next lock
    /// acquisition.
    fn handle_prepare_cycle(
        &mut self,
        now_sec: i64,
        max_lessons: usize,
    ) -> Result<PreparedCycle, CoordinatorError> {
        if self.ledger.is_none() {
            return Err(CoordinatorError::DreamCycle(
                "this coordinator was opened without the project writer lock".to_string(),
            ));
        }
        self.check_store()?;
        if self
            .open_cycle
            .as_ref()
            .is_some_and(|open| open.lease.strong_count() > 0)
        {
            return Err(CoordinatorError::CycleInProgress);
        }
        match dream_cycle::ensure_not_in_progress(&self.agent_root) {
            Ok(()) => {}
            Err(DreamCycleError::InProgress) => return Err(CoordinatorError::CycleInProgress),
            Err(e) => return Err(CoordinatorError::DreamCycle(e.to_string())),
        }

        self.ensure_live_log()?;
        let bytes = self.read_log()?;
        // Commit reads only the bytes appended after these, so they must be
        // exactly the file `file` writes, up to a line boundary.
        let read_under = (bytes.len() as u64 == self.identity.len
            && bytes.last().is_none_or(|b| *b == b'\n'))
        .then_some((self.identity, self.outside_changes));
        let raw = episodic::raw_lines(&bytes);
        let selected = dream_cycle::select(&raw, now_sec, max_lessons);

        let id = self.next_cycle_id;
        self.next_cycle_id += 1;
        let lease = Arc::new(());
        self.open_cycle = Some(OpenCycle {
            id,
            lease: Arc::downgrade(&lease),
            now_sec,
            raw,
            max_lessons,
            composed_for: selected.iter().map(|s| s.cluster_key.clone()).collect(),
            read_under,
        });
        Ok(PreparedCycle {
            selected,
            ticket: CycleTicket { id, _lease: lease },
        })
    }

    /// WEG-271 / BZR-1241: commit the cycle `ticket` names, then reopen the
    /// append fd.
    ///
    /// The plan covers the lines Prepare read plus every line appended since.
    /// If the log changed outside dreamd during the window, the whole log is
    /// read again and the body is the deterministic one. The plan rewrites the
    /// log when it pins a cited record (on cluster promotion) or prunes one,
    /// and the commit renames the staged log over `AGENT_LEARNINGS.jsonl`,
    /// leaving `self.file` pointing at an orphaned inode. It reopens on every
    /// exit path past the ticket check, error included, so the next append
    /// lands on the live inode whether or not the commit replaced the file and
    /// whether or not the cycle succeeded. The staged log is a well-formed
    /// file, so no `episodic::recover` scan is needed on reopen.
    fn handle_commit_cycle(
        &mut self,
        ticket: CycleTicket,
        cycle_date: &str,
        bodies: ComposedBodies,
        held: bool,
    ) -> Result<DecayResult, CoordinatorError> {
        let Some(ledger) = self.ledger.clone() else {
            return Err(CoordinatorError::DreamCycle(
                "this coordinator was opened without the project writer lock".to_string(),
            ));
        };
        let Some(open) = self.open_cycle.take_if(|open| open.id == ticket.id) else {
            return Err(CoordinatorError::DreamCycle(
                "no prepared dream cycle for this ticket".to_string(),
            ));
        };
        let result = self.commit_open_cycle(open, &ledger, cycle_date, bodies, held);
        // Every exit path reopens: the commit can fail after its rename has
        // already replaced the log.
        let reopened = self.reopen();
        drop(ticket);
        match (result, reopened) {
            (Ok(decay), Ok(())) => Ok(decay),
            (Ok(_), Err(e)) => Err(e.into()),
            (Err(e), reopened) => {
                if let Err(re) = reopened {
                    tracing::warn!(
                        error = %re,
                        "could not reopen the episodic log after a failed dream cycle"
                    );
                }
                Err(e)
            }
        }
    }

    /// The commit itself, without the reopen.
    fn commit_open_cycle(
        &mut self,
        mut open: OpenCycle,
        ledger: &Ledger,
        cycle_date: &str,
        bodies: ComposedBodies,
        held: bool,
    ) -> Result<DecayResult, CoordinatorError> {
        ledger.check_store()?;
        // Only a body for a cluster Prepare selected can be written.
        let mut prepared_bodies = ComposedBodies::default();
        for (key, body) in bodies.iter() {
            if open.composed_for.iter().any(|k| k == key) {
                prepared_bodies.insert(key, body.clone());
            }
        }
        let (raw, bodies) = match self.log_since(&mut open)? {
            Some(raw) => (raw, prepared_bodies),
            None => {
                tracing::warn!(
                    path = %self.jsonl_path.display(),
                    "the episodic log changed outside dreamd during the model call; \
                     writing the deterministic body"
                );
                // Handle the change the way an append would before reading:
                // end a foreign final line, raise the minter's floor, and
                // flag the resync.
                self.ensure_live_log()?;
                let bytes = self.read_log()?;
                (episodic::raw_lines(&bytes), ComposedBodies::default())
            }
        };
        let decay = dream_cycle::commit(
            &self.agent_root,
            ledger,
            open.now_sec,
            cycle_date,
            &raw,
            open.max_lessons,
            &bodies,
            held,
        )
        .map_err(|e| CoordinatorError::DreamCycle(e.to_string()))?;
        // The log the commit wrote is `raw` without the decayed records: the
        // plan drops by id and keeps every other record's id (`patch_lines`).
        let decayed: HashSet<&EventId> = decay.decayed_ids.iter().collect();
        let tail_id = raw
            .iter()
            .filter_map(|line| line.parsed.as_ref())
            .map(|record| &record.id)
            .filter(|id| !decayed.contains(id))
            .max()
            .cloned();
        self.append_mark
            .lock()
            .expect("append mark poisoned")
            .tail_id = tail_id;
        Ok(decay)
    }

    /// The whole log as of now, from `open`'s lines plus the bytes this
    /// coordinator appended since Prepare read them. `None` when the log
    /// changed any other way in between: an outside change was handled, the
    /// path holds another file or another length, the file is not the one
    /// Prepare read, or Prepare's read did not match what `file` wrote.
    fn log_since(&self, open: &mut OpenCycle) -> std::io::Result<Option<Vec<RawLine>>> {
        let Some((at, changes)) = open.read_under else {
            return Ok(None);
        };
        if changes != self.outside_changes
            || LogIdentity::at(&self.jsonl_path)? != Some(self.identity)
            || !self.identity.same_file(&at)
            || self.identity.len < at.len
        {
            return Ok(None);
        }
        let mut tail = vec![0u8; (self.identity.len - at.len) as usize];
        read_exact_at(&self.file, &mut tail, at.len)?;
        // Prepare's bytes end at a line boundary, so the two line lists
        // concatenate to the lines of the whole file.
        let mut raw = std::mem::take(&mut open.raw);
        raw.extend(episodic::raw_lines(&tail));
        Ok(Some(raw))
    }

    /// The bytes at `jsonl_path`; an absent file is empty.
    fn read_log(&self) -> std::io::Result<Vec<u8>> {
        match std::fs::read(&self.jsonl_path) {
            Ok(bytes) => Ok(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// DRM-51: refuse a write once the store was replaced under the writer
    /// lock. A coordinator from `open_at` has no lock to check.
    fn check_store(&self) -> Result<(), CoordinatorError> {
        match &self.ledger {
            Some(ledger) => Ok(ledger.check_store()?),
            None => Ok(()),
        }
    }

    /// Point `file` at whatever is at `jsonl_path` now.
    fn reopen(&mut self) -> std::io::Result<()> {
        self.file = open_append(&self.jsonl_path)?;
        self.identity = LogIdentity::of(&self.jsonl_path)?;
        Ok(())
    }

    /// Before a write: if the file at the path is not the one `file` last
    /// wrote, reopen it.
    fn ensure_live_log(&mut self) -> Result<(), CoordinatorError> {
        if LogIdentity::at(&self.jsonl_path)? != Some(self.identity) {
            self.reopen_after_external_change()?;
        }
        Ok(())
    }

    /// After a write of `written` bytes: if the path no longer shows that
    /// write, reopen it, and append `learning` again unless the file now at the
    /// path already holds its id.
    fn confirm_landed(
        &mut self,
        learning: &AgentLearning,
        written: usize,
    ) -> Result<(), CoordinatorError> {
        self.identity.len += written as u64;
        if LogIdentity::at(&self.jsonl_path)? == Some(self.identity) {
            return Ok(());
        }
        let records = self.reopen_after_external_change()?;
        if !records.iter().any(|r| r.id == learning.id) {
            let written = episodic::append(&mut self.file, learning)?;
            self.identity.len += written as u64;
        }
        Ok(())
    }

    /// Something other than this coordinator replaced or edited the log.
    /// Reopen it, end a foreign final line that lacks `\n`, and raise the
    /// minter's floor to the file's largest id. Returns the file's records.
    fn reopen_after_external_change(&mut self) -> Result<Vec<AgentLearning>, CoordinatorError> {
        self.reopen()?;
        let len = self.file.metadata()?.len();
        if len > 0 {
            let mut last = [0u8; 1];
            read_exact_at(&self.file, &mut last, len - 1)?;
            if last[0] != b'\n' {
                // End the foreign line, so the next append starts its own line
                // instead of extending that one.
                self.file.write_all(b"\n")?;
                self.file.sync_data()?;
            }
        }
        let records = episodic::read_all(&self.jsonl_path)?;
        self.minter
            .observe(records.iter().map(|r| &r.id), SystemTime::now());
        // The tail is the log as this coordinator last read it; `appended`
        // counts its own appends and stays (BZR-1243).
        self.append_mark
            .lock()
            .expect("append mark poisoned")
            .tail_id = records.iter().map(|r| &r.id).max().cloned();
        self.identity = LogIdentity::of(&self.jsonl_path)?;
        tracing::warn!(
            path = %self.jsonl_path.display(),
            "episodic log changed outside the coordinator; reopened it"
        );
        // This function is sync; `handle_append` sends the resync.
        self.resync_pending = true;
        self.outside_changes += 1;
        Ok(records)
    }

    /// Hand one durable append to the indexer task, **awaiting** the send.
    ///
    /// The await is the point. A bounded channel that is momentarily full must
    /// block this actor, not shed the message: a shed append would stay out of
    /// recall until the next coverage pass (the next open, or a resync), while
    /// later appends answer queries. Blocking here stops the coordinator
    /// reading its own inbox, so ingress degrades honestly instead of returning
    /// 201 for a record recall does not see: the in-flight learns already
    /// queued in the 256-slot coordinator channel just *wait* (no per-request
    /// timeout), and only overflow past that inbox meets the `Supervisor`'s
    /// separate 100 ms send timeout and becomes an HTTP 503. Sustained overload therefore surfaces as
    /// 503, a brief park as latency — and only on the HTTP ingress: the
    /// in-process `dreamd mcp` path sends on this channel without that timeout,
    /// so it waits.
    ///
    /// The append is acked once the indexer *accepts* the message; the Tantivy
    /// commit lands on the 5 s cadence, or sooner when a recall asks for it
    /// (BZR-1437). A closed channel is terminal for live routing: warn once,
    /// drop the sender, and let the next open's coverage pass pick the append
    /// up.
    async fn route_to_indexer(&mut self, event_id: &EventId, learning: &AgentLearning) {
        let Some(tx) = self.indexer_tx.as_ref() else {
            return;
        };
        let msg = crate::server::tantivy_handle::IndexerMsg::Append {
            event_id: event_id.clone(),
            learning: learning.clone(),
        };
        if tx.send(msg).await.is_err() {
            tracing::warn!(
                "indexer channel closed; dropping sender — subsequent appends will not be indexed live"
            );
            self.indexer_tx = None;
        }
    }

    /// Ask the indexer to run its coverage pass, **awaiting** the send for the
    /// same reason [`Self::route_to_indexer`] does. A closed channel follows
    /// that function's rule.
    async fn send_resync(&mut self) {
        let Some(tx) = self.indexer_tx.as_ref() else {
            return;
        };
        let msg = crate::server::tantivy_handle::IndexerMsg::Resync { ack: None };
        if tx.send(msg).await.is_err() {
            tracing::warn!(
                "indexer channel closed; dropping sender — subsequent appends will not be indexed live"
            );
            self.indexer_tx = None;
        }
    }
}

/// The append fd. `read` is for the tail check after an outside change; every
/// write goes to the end of the file.
fn open_append(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)
}

/// What the coordinator expects at `jsonl_path`. The indexer's tick compares
/// the same file and its length.
///
/// Unix stores the device and inode. Windows stores the volume serial and file
/// index from the `file-id` crate (`GetFileInformationByHandle` stays in that
/// crate). `extra` is the high 64 bits of a 128-bit Windows file id, and 0
/// everywhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LogIdentity {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    extra: u64,
    pub(crate) len: u64,
}

impl LogIdentity {
    /// The file at `path`, including its length.
    fn of(path: &Path) -> std::io::Result<Self> {
        let meta = std::fs::metadata(path)?;
        Self::from_meta(path, &meta)
    }

    /// `None` when nothing is at `path`.
    pub(crate) fn at(path: &Path) -> std::io::Result<Option<Self>> {
        match std::fs::metadata(path) {
            Ok(meta) => Ok(Some(Self::from_meta(path, &meta)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Same file, ignoring length.
    pub(crate) fn same_file(&self, other: &Self) -> bool {
        self.dev == other.dev && self.ino == other.ino && self.extra == other.extra
    }

    #[cfg(unix)]
    fn from_meta(_path: &Path, meta: &std::fs::Metadata) -> std::io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            extra: 0,
            len: meta.len(),
        })
    }

    #[cfg(windows)]
    fn from_meta(path: &Path, meta: &std::fs::Metadata) -> std::io::Result<Self> {
        let id = file_id::get_file_id(path).map_err(std::io::Error::other)?;
        let (dev, ino, extra) = match id {
            file_id::FileId::LowRes {
                volume_serial_number,
                file_index,
            } => (u64::from(volume_serial_number), file_index, 0),
            file_id::FileId::HighRes {
                volume_serial_number,
                file_id,
            } => (volume_serial_number, file_id as u64, (file_id >> 64) as u64),
            file_id::FileId::Inode { .. } => {
                return Err(std::io::Error::other(
                    "file-id returned an inode id on Windows",
                ));
            }
        };
        Ok(Self {
            dev,
            ino,
            extra,
            len: meta.len(),
        })
    }
}

/// Read `buf.len()` bytes at `offset`. Unix uses `read_exact_at`. Windows uses
/// `seek_read`, which does not promise a full buffer.
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let n = file.seek_read(buf, offset)?;
        if n == buf.len() {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "short read of the episodic log",
            ))
        }
    }
}

/// What makes two appends the same learning for a dedup key (DRM-106): the
/// fields ingress built, never the placeholders the coordinator overwrites.
fn learning_fingerprint(learning: &AgentLearning) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    learning.content.hash(&mut hasher);
    learning.skill_action.hash(&mut hasher);
    learning.source_harness.hash(&mut hasher);
    learning.pain.to_bits().hash(&mut hasher);
    learning.importance.to_bits().hash(&mut hasher);
    learning.pinned.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consolidation::LessonBodySource;
    use crate::writer_lock::{WriterKind, WriterLock};
    use chrono::{DateTime, Utc};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    const SAMPLE_ULID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("dreamd-coord-{tag}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn placeholder_id() -> EventId {
        EventId::parse(&format!("evt_{SAMPLE_ULID}")).unwrap()
    }

    fn sample_learning() -> AgentLearning {
        AgentLearning {
            x_source: None,
            schema_version: "1.0.0".to_string(),
            id: placeholder_id(),
            timestamp: DateTime::parse_from_rfc3339("2026-05-13T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            pain: 6.0,
            importance: 7.0,
            pinned: false,
            skill_action: "rust.cargo.coordinator_test".to_string(),
            source_harness: "test-harness".to_string(),
            content: "coordinator round-trip body".to_string(),
        }
    }

    async fn spawn_coordinator(
        root: &Path,
        jsonl: &Path,
    ) -> (
        mpsc::Sender<MemoryCoordinatorMsg>,
        tokio::task::JoinHandle<()>,
    ) {
        let (tx, rx) = mpsc::channel::<MemoryCoordinatorMsg>(8);
        let coordinator = MemoryCoordinator::open_at(jsonl, root, rx, None).expect("open coord");
        let handle = tokio::spawn(coordinator.run());
        (tx, handle)
    }

    async fn shutdown(tx: mpsc::Sender<MemoryCoordinatorMsg>, h: tokio::task::JoinHandle<()>) {
        let (sh_tx, sh_rx) = oneshot::channel();
        tx.send(MemoryCoordinatorMsg::Shutdown { response_tx: sh_tx })
            .await
            .expect("send shutdown");
        sh_rx.await.expect("shutdown ack");
        h.await.expect("coordinator joined");
    }

    #[tokio::test]
    async fn append_learning_mints_id_and_persists_durably() {
        let dir = unique_tmp_dir("append");
        let path = dir.join("AGENT_LEARNINGS.jsonl");
        let (tx, handle) = spawn_coordinator(&dir, &path).await;

        let learning = sample_learning();
        let (resp_tx, resp_rx) = oneshot::channel();
        tx.send(MemoryCoordinatorMsg::AppendLearning {
            evidence: crate::labels::AppendEvidence::in_process(),
            learning: learning.clone(),
            client_dedup_key: None,
            response_tx: resp_tx,
        })
        .await
        .expect("send append");

        let outcome = resp_rx.await.expect("oneshot recv").expect("append ok");
        let minted = outcome.id;
        // Coordinator overwrote the placeholder id with a freshly minted one.
        assert_ne!(minted, learning.id);
        assert!(minted.as_str().starts_with("evt_"));
        assert_eq!(minted.as_str().len(), "evt_".len() + 26);
        assert_ne!(
            outcome.timestamp, learning.timestamp,
            "client-supplied timestamp must be server-stamped"
        );

        let raw = std::fs::read_to_string(&path).expect("read jsonl");
        let line = raw.lines().next().expect("at least one line");
        let decoded: AgentLearning = serde_json::from_str(line).expect("deserialize");
        assert_eq!(decoded.id, minted);
        assert_eq!(decoded.timestamp, outcome.timestamp);
        assert_eq!(decoded.content, learning.content);

        shutdown(tx, handle).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn idempotency_lru_short_circuits_on_dedup_key_hit() {
        let dir = unique_tmp_dir("lru");
        let path = dir.join("AGENT_LEARNINGS.jsonl");
        let (tx, handle) = spawn_coordinator(&dir, &path).await;

        let dedup = Some("client-req-42".to_string());

        // First call: writes one line.
        let (r1_tx, r1_rx) = oneshot::channel();
        tx.send(MemoryCoordinatorMsg::AppendLearning {
            evidence: crate::labels::AppendEvidence::in_process(),
            learning: sample_learning(),
            client_dedup_key: dedup.clone(),
            response_tx: r1_tx,
        })
        .await
        .unwrap();
        let id1 = r1_rx.await.unwrap().unwrap().id;

        // Second call with same dedup key: must return same id, no new line.
        let (r2_tx, r2_rx) = oneshot::channel();
        tx.send(MemoryCoordinatorMsg::AppendLearning {
            evidence: crate::labels::AppendEvidence::in_process(),
            learning: sample_learning(),
            client_dedup_key: dedup,
            response_tx: r2_tx,
        })
        .await
        .unwrap();
        let id2 = r2_rx.await.unwrap().unwrap().id;
        assert_eq!(id1, id2, "dedup hit must return cached EventId");

        shutdown(tx, handle).await;

        // Exactly one line on disk.
        let raw = std::fs::read_to_string(&path).expect("read jsonl");
        let lines: Vec<&str> = raw.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 1, "second call must not produce a second line");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Append `learning` with `key`; returns `(deduplicated, id)`.
    async fn append_with_key(
        tx: &mpsc::Sender<MemoryCoordinatorMsg>,
        learning: AgentLearning,
        key: &str,
    ) -> (bool, EventId) {
        let (r_tx, r_rx) = oneshot::channel();
        tx.send(MemoryCoordinatorMsg::AppendLearning {
            evidence: crate::labels::AppendEvidence::in_process(),
            learning,
            client_dedup_key: Some(key.to_string()),
            response_tx: r_tx,
        })
        .await
        .unwrap();
        let outcome = r_rx.await.unwrap().unwrap();
        (outcome.deduplicated, outcome.id)
    }

    fn log_lines(path: &Path) -> usize {
        std::fs::read_to_string(path)
            .expect("read jsonl")
            .lines()
            .filter(|l| !l.is_empty())
            .count()
    }

    /// DRM-106 test 1 (LP-MCP-04): a key names one learning. The same key
    /// with other content is written with its own id, and a retry of either
    /// learning dedups to that learning's id.
    #[tokio::test]
    async fn same_key_new_content_is_stored() {
        let dir = unique_tmp_dir("same-key-new-content");
        let path = dir.join("AGENT_LEARNINGS.jsonl");
        let (tx, handle) = spawn_coordinator(&dir, &path).await;

        let a = sample_learning();
        let mut b = sample_learning();
        b.content = "a correction of the first learning".to_string();

        let (dedup, id1) = append_with_key(&tx, a.clone(), "k").await;
        assert!(!dedup, "A is written");
        let (dedup, id2) = append_with_key(&tx, b.clone(), "k").await;
        assert!(!dedup, "B, the same key with other content, is written");
        assert_ne!(id1, id2, "B has its own id");
        assert_eq!(
            append_with_key(&tx, a, "k").await,
            (true, id1),
            "a retry of A dedups to A's id"
        );
        assert_eq!(
            append_with_key(&tx, b, "k").await,
            (true, id2),
            "a retry of B dedups to B's id"
        );

        shutdown(tx, handle).await;
        assert_eq!(log_lines(&path), 2, "A and B, once each");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// DRM-106 test 2: every field ingress built is part of the learning, so
    /// changing any one of them alone makes the second append a write.
    #[tokio::test]
    async fn same_key_any_field_changed_is_stored() {
        /// Changes one field of a learning.
        type Change = fn(&mut AgentLearning);
        let changes: [(&str, Change); 5] = [
            ("skill_action", |l| {
                l.skill_action = "rust::other".to_string()
            }),
            ("source_harness", |l| {
                l.source_harness = "other-harness".to_string()
            }),
            ("pain", |l| l.pain = 6.5),
            ("importance", |l| l.importance = 7.5),
            ("pinned", |l| l.pinned = true),
        ];
        for (field, change) in changes {
            let dir = unique_tmp_dir(&format!("same-key-{field}"));
            let path = dir.join("AGENT_LEARNINGS.jsonl");
            let (tx, handle) = spawn_coordinator(&dir, &path).await;

            let first = sample_learning();
            let mut second = sample_learning();
            change(&mut second);
            let (_, id1) = append_with_key(&tx, first, "k").await;
            let (dedup, id2) = append_with_key(&tx, second, "k").await;
            assert!(!dedup, "{field} changed: the second append is written");
            assert_ne!(id1, id2, "{field} changed: its own id");

            shutdown(tx, handle).await;
            assert_eq!(log_lines(&path), 2, "{field} changed: two lines");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// DRM-98: an empty or all-whitespace key is no key. Four different
    /// learnings sent with `""`, `""`, `"  "` and `"\t"` are all written,
    /// each with its own id. A real key still dedups.
    #[tokio::test]
    async fn an_empty_or_blank_dedup_key_is_no_key() {
        let dir = unique_tmp_dir("blank-dedup");
        let path = dir.join("AGENT_LEARNINGS.jsonl");
        let (tx, handle) = spawn_coordinator(&dir, &path).await;

        let mut ids = Vec::new();
        for (i, key) in ["", "", "  ", "\t"].into_iter().enumerate() {
            let mut learning = sample_learning();
            learning.content = format!("learning number {i}");
            let (r_tx, r_rx) = oneshot::channel();
            tx.send(MemoryCoordinatorMsg::AppendLearning {
                evidence: crate::labels::AppendEvidence::in_process(),
                learning,
                client_dedup_key: Some(key.to_string()),
                response_tx: r_tx,
            })
            .await
            .unwrap();
            let outcome = r_rx.await.unwrap().unwrap();
            assert!(!outcome.deduplicated, "key {key:?} must not dedup");
            ids.push(outcome.id);
        }
        let (r_tx, r_rx) = oneshot::channel();
        tx.send(MemoryCoordinatorMsg::AppendLearning {
            evidence: crate::labels::AppendEvidence::in_process(),
            learning: sample_learning(),
            client_dedup_key: Some(String::new()),
            response_tx: r_tx,
        })
        .await
        .unwrap();
        assert!(!r_rx.await.unwrap().unwrap().deduplicated);
        for want_dedup in [false, true] {
            let (r_tx, r_rx) = oneshot::channel();
            tx.send(MemoryCoordinatorMsg::AppendLearning {
                evidence: crate::labels::AppendEvidence::in_process(),
                learning: sample_learning(),
                client_dedup_key: Some("k1".to_string()),
                response_tx: r_tx,
            })
            .await
            .unwrap();
            assert_eq!(r_rx.await.unwrap().unwrap().deduplicated, want_dedup);
        }

        shutdown(tx, handle).await;

        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 4, "four distinct ids");
        let raw = std::fs::read_to_string(&path).expect("read jsonl");
        assert_eq!(
            raw.lines().filter(|l| !l.is_empty()).count(),
            6,
            "k1 written once"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn payload_over_4kib_rejected_with_payload_too_large() {
        let dir = unique_tmp_dir("toobig");
        let path = dir.join("AGENT_LEARNINGS.jsonl");
        let (tx, handle) = spawn_coordinator(&dir, &path).await;

        let mut huge = sample_learning();
        // 5 KiB of content guarantees > 4096 byte serialized line.
        huge.content = "x".repeat(5 * 1024);

        let (resp_tx, resp_rx) = oneshot::channel();
        tx.send(MemoryCoordinatorMsg::AppendLearning {
            evidence: crate::labels::AppendEvidence::in_process(),
            learning: huge,
            client_dedup_key: None,
            response_tx: resp_tx,
        })
        .await
        .unwrap();
        let err = resp_rx
            .await
            .unwrap()
            .expect_err("oversized payload must be rejected");
        match err {
            CoordinatorError::PayloadTooLarge { size, max } => {
                assert!(size > max);
                assert_eq!(max, MAX_LEARNING_LINE_BYTES);
            }
            other => panic!("expected PayloadTooLarge, got {other:?}"),
        }

        shutdown(tx, handle).await;

        // Nothing was written to disk.
        let raw = std::fs::read_to_string(&path).expect("read jsonl");
        assert!(raw.is_empty(), "rejected payload must leave file untouched");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn malformed_tail_skipped_on_startup() {
        let dir = unique_tmp_dir("recover");
        let path = dir.join("AGENT_LEARNINGS.jsonl");

        // Prime the file with one good line plus a torn partial line.
        let good = sample_learning();
        let mut good_line = serde_json::to_string(&good).unwrap();
        good_line.push('\n');
        let partial = "{\"schema_version\":\"1.0.0\",\"id\":\"evt_TRUNCAT"; // no \n
        let mut primed = good_line.as_bytes().to_vec();
        primed.extend_from_slice(partial.as_bytes());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, &primed).unwrap();

        // Construct the coordinator — recovery should truncate the torn tail.
        let (tx, handle) = spawn_coordinator(&dir, &path).await;

        // File on disk now contains only the one good line.
        let after = std::fs::read_to_string(&path).expect("read jsonl");
        let lines: Vec<&str> = after.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 1, "torn tail must be truncated");
        let decoded: AgentLearning = serde_json::from_str(lines[0]).expect("recovered line parses");
        assert_eq!(decoded.content, good.content);

        // Subsequent append lands on a clean boundary.
        let (resp_tx, resp_rx) = oneshot::channel();
        tx.send(MemoryCoordinatorMsg::AppendLearning {
            evidence: crate::labels::AppendEvidence::in_process(),
            learning: sample_learning(),
            client_dedup_key: None,
            response_tx: resp_tx,
        })
        .await
        .unwrap();
        let _new_id = resp_rx.await.unwrap().expect("append after recovery").id;

        shutdown(tx, handle).await;

        let after2 = std::fs::read_to_string(&path).expect("re-read jsonl");
        let lines2: Vec<&str> = after2.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(
            lines2.len(),
            2,
            "one recovered + one new = two complete lines"
        );
        for line in &lines2 {
            let _: AgentLearning = serde_json::from_str(line).expect("each line parses cleanly");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fixed clock for the dream-cycle fixture; the coordinator restamps appends.
    const CYCLE_NOW_SEC: i64 = 1_780_000_000;

    fn learning_with(id: &EventId, skill: &str, content: &str, ts: i64) -> AgentLearning {
        AgentLearning {
            id: id.clone(),
            timestamp: DateTime::from_timestamp(ts, 0).expect("valid timestamp"),
            skill_action: skill.to_string(),
            content: content.to_string(),
            ..sample_learning()
        }
    }

    fn jsonl_line(learning: &AgentLearning) -> String {
        let mut line = serde_json::to_string(learning).expect("serialize learning");
        line.push('\n');
        line
    }

    /// An id `offset` from the wall clock, so the coordinator's own clock read
    /// sits on the other side of it.
    fn id_from_now(offset: std::time::Duration, ahead: bool) -> EventId {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_millis() as u64;
        let delta = offset.as_millis() as u64;
        let ms = if ahead {
            now_ms + delta
        } else {
            now_ms - delta
        };
        EventId::parse(&format!("evt_{}", ulid::Ulid::from_parts(ms, 0))).unwrap()
    }

    /// Open the way a writer does: `.agent/`, the project writer lock, then
    /// the coordinator with the lock's ledger. The lock is returned so it
    /// outlives the test.
    fn open_coordinator(
        root: &AgentRoot,
    ) -> (
        MemoryCoordinator,
        mpsc::Sender<MemoryCoordinatorMsg>,
        WriterLock,
    ) {
        std::fs::create_dir_all(root.episodic_dir()).expect("create .agent/");
        let lock = WriterLock::acquire(root, WriterKind::Watch).expect("project writer lock");
        let (tx, rx) = mpsc::channel::<MemoryCoordinatorMsg>(8);
        let mut c =
            MemoryCoordinator::open_at(&root.episodic_jsonl(), root.project_root(), rx, None)
                .expect("open coord");
        c.ledger = Some(lock.ledger().clone());
        (c, tx, lock)
    }

    async fn append_via(
        tx: &mpsc::Sender<MemoryCoordinatorMsg>,
        learning: AgentLearning,
    ) -> EventId {
        let (response_tx, response_rx) = oneshot::channel();
        tx.send(MemoryCoordinatorMsg::AppendLearning {
            evidence: crate::labels::AppendEvidence::in_process(),
            learning,
            client_dedup_key: None,
            response_tx,
        })
        .await
        .expect("send append");
        response_rx
            .await
            .expect("oneshot recv")
            .expect("append ok")
            .id
    }

    /// Replace the log the way `git checkout` does: write a sibling, rename it over.
    #[cfg(unix)]
    fn replace_by_rename(jsonl: &Path, bytes: &[u8]) {
        let sibling = jsonl.with_extension("checkout");
        std::fs::write(&sibling, bytes).unwrap();
        std::fs::rename(&sibling, jsonl).unwrap();
    }

    #[cfg(unix)]
    fn ino(meta: &std::fs::Metadata) -> u64 {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    }

    #[test]
    fn append_fd_writes_after_bytes_another_handle_appended() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let (mut c, _tx, _lock) = open_coordinator(&root);

        let x = learning_with(
            &id_from_now(std::time::Duration::from_secs(60), false),
            "rust::other_handle",
            "written by another handle",
            CYCLE_NOW_SEC,
        );
        let mut other = OpenOptions::new()
            .append(true)
            .open(root.episodic_jsonl())
            .unwrap();
        other.write_all(jsonl_line(&x).as_bytes()).unwrap();
        drop(other);

        let y = learning_with(
            &placeholder_id(),
            "rust::coordinator",
            "written by the coordinator fd",
            CYCLE_NOW_SEC,
        );
        episodic::append(&mut c.file, &y).unwrap();

        let body = std::fs::read_to_string(root.episodic_jsonl()).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "both lines must be in the file; file holds:\n{body}"
        );
        for line in lines {
            let _: AgentLearning = serde_json::from_str(line).expect("each line parses");
        }
    }

    #[tokio::test]
    async fn minted_id_is_above_a_log_id_ahead_of_the_clock() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        std::fs::create_dir_all(root.episodic_dir()).unwrap();
        let seeded = id_from_now(std::time::Duration::from_secs(3600), true);
        std::fs::write(
            root.episodic_jsonl(),
            jsonl_line(&learning_with(
                &seeded,
                "rust::seed",
                "an hour ahead",
                CYCLE_NOW_SEC,
            )),
        )
        .unwrap();

        let (tx, handle) = spawn_coordinator(root.project_root(), &root.episodic_jsonl()).await;
        let minted = append_via(&tx, sample_learning()).await;
        shutdown(tx, handle).await;

        assert!(
            minted > seeded,
            "{minted} must sort above the seeded {seeded}"
        );
    }

    #[tokio::test]
    async fn minted_id_is_above_a_terminated_final_record() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        std::fs::create_dir_all(root.episodic_dir()).unwrap();
        let seeded = id_from_now(std::time::Duration::from_secs(3600), true);
        let line = jsonl_line(&learning_with(
            &seeded,
            "rust::seed",
            "an hour ahead, no newline",
            CYCLE_NOW_SEC,
        ));
        std::fs::write(root.episodic_jsonl(), line.trim_end_matches('\n')).unwrap();

        let (tx, handle) = spawn_coordinator(root.project_root(), &root.episodic_jsonl()).await;
        let minted = append_via(&tx, sample_learning()).await;
        shutdown(tx, handle).await;

        assert!(
            minted > seeded,
            "{minted} must sort above the seeded {seeded}"
        );
        let records = episodic::read_all(&root.episodic_jsonl()).unwrap();
        let ids: Vec<&EventId> = records.iter().map(|r| &r.id).collect();
        assert_eq!(ids, vec![&seeded, &minted], "both records are in the log");
    }

    #[cfg(unix)]
    #[test]
    fn failed_cycle_reopens_the_append_fd() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        std::fs::create_dir_all(root.episodic_dir()).unwrap();
        std::fs::create_dir_all(root.semantic_dir()).unwrap();
        let mut body = String::new();
        for (tail, hours, content) in [
            ("FA0", 3, "unwrap panicked in the handler"),
            ("FA1", 2, "unwrap panicked in the parser"),
            ("FA2", 1, "unwrap panicked in the loader"),
        ] {
            let id = EventId::parse(&format!("evt_01ARZ3NDEKTSV4RRFFQ69G5{tail}")).unwrap();
            body.push_str(&jsonl_line(&learning_with(
                &id,
                "rust::eh",
                content,
                CYCLE_NOW_SEC - hours * 3600,
            )));
        }
        std::fs::write(root.episodic_jsonl(), body).unwrap();
        // A regular file where the ledger's directory goes: the commit's ledger
        // append fails after the rename of the log.
        std::fs::create_dir_all(root.dreamd_dir()).unwrap();
        std::fs::write(root.provenance_dir(), b"not a directory").unwrap();

        let (mut c, _tx, _lock) = open_coordinator(&root);
        let before = ino(&c.file.metadata().unwrap());

        let prepared = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1).expect("prepare");
        let result = c.handle_commit_cycle(
            prepared.ticket,
            "2026-05-28",
            ComposedBodies::default(),
            false,
        );
        assert!(
            result.is_err(),
            "precondition: the cycle fails; got {result:?}"
        );
        let at_path = ino(&std::fs::metadata(root.episodic_jsonl()).unwrap());
        assert_ne!(at_path, before, "precondition: the commit renamed the log");

        assert_eq!(
            ino(&c.file.metadata().unwrap()),
            at_path,
            "a failed cycle must still point the append fd at the file at the path"
        );
    }

    /// BZR-1243: the mark follows the log the coordinator read and wrote.
    #[cfg(unix)]
    #[tokio::test]
    async fn append_mark_tracks_open_appends_and_cycle_commits() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        std::fs::create_dir_all(root.episodic_dir()).unwrap();
        let id =
            |tail: &str| EventId::parse(&format!("evt_01ARZ3NDEKTSV4RRFFQ69G5{tail}")).unwrap();
        let (a, b, c) = (id("FA0"), id("FA1"), id("FA2"));
        // Out of id order; B is pinned and survives the cycle's decay.
        let mut body = String::new();
        for (record, pinned) in [(&a, false), (&c, false), (&b, true)] {
            let learning = AgentLearning {
                pinned,
                ..learning_with(record, "rust::eh", "mark fixture", CYCLE_NOW_SEC)
            };
            body.push_str(&jsonl_line(&learning));
        }
        std::fs::write(root.episodic_jsonl(), body).unwrap();

        let (mut coord, _tx, _lock) = open_coordinator(&root);
        let mark = coord.append_mark_handle();
        let read = || mark.lock().unwrap().clone();
        assert_eq!(
            read(),
            AppendMark {
                tail_id: Some(c.clone()),
                appended: 0
            }
        );

        let first = coord
            .handle_append(
                sample_learning(),
                Some("key".to_string()),
                &AppendEvidence::in_process(),
            )
            .await
            .expect("append");
        assert!(!first.deduplicated);
        assert_eq!(
            read(),
            AppendMark {
                tail_id: Some(first.id.clone()),
                appended: 1
            }
        );

        let repeat = coord
            .handle_append(
                sample_learning(),
                Some("key".to_string()),
                &AppendEvidence::in_process(),
            )
            .await
            .expect("dedup append");
        assert!(repeat.deduplicated, "precondition: a dedup-key hit");
        assert_eq!(
            read(),
            AppendMark {
                tail_id: Some(first.id.clone()),
                appended: 1
            },
            "a dedup-key hit is not an append"
        );

        // Ten years on: every unpinned record decays, and nothing promotes.
        let later = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 10 * 365 * 86_400;
        let prepared = coord.handle_prepare_cycle(later, 1).expect("prepare");
        assert!(
            prepared.selected.is_empty(),
            "precondition: nothing promotes"
        );
        let decay = coord
            .handle_commit_cycle(
                prepared.ticket,
                CYCLE_DATE,
                ComposedBodies::default(),
                false,
            )
            .expect("commit");
        assert_eq!(decay.kept_count, 1, "precondition: only B is left");
        assert_eq!(
            read(),
            AppendMark {
                tail_id: Some(b.clone()),
                appended: 1
            }
        );
    }

    /// BZR-1243: a re-read after an outside change moves the tail to the
    /// file's largest id and leaves `appended` alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn append_mark_follows_a_reread_after_an_outside_change() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        std::fs::create_dir_all(root.episodic_dir()).unwrap();
        let (a, b) = (eh_id("FA0"), eh_id("FA1"));
        let line = |id: &EventId| {
            jsonl_line(&learning_with(
                id,
                "rust::eh",
                "mark fixture",
                CYCLE_NOW_SEC,
            ))
        };
        std::fs::write(root.episodic_jsonl(), line(&a) + &line(&b)).unwrap();

        let (c, tx, _lock) = open_coordinator(&root);
        let mark = c.append_mark_handle();
        let read = || mark.lock().unwrap().clone();
        let handle = tokio::spawn(c.run());
        let minted = append_via(&tx, sample_learning()).await;
        assert_eq!(
            read(),
            AppendMark {
                tail_id: Some(minted),
                appended: 1
            },
            "precondition: one append"
        );

        // A `git checkout` to an older log that holds only A.
        replace_by_rename(&root.episodic_jsonl(), line(&a).as_bytes());
        let (response_tx, response_rx) = oneshot::channel();
        tx.send(MemoryCoordinatorMsg::PrepareCycle {
            now_sec: CYCLE_NOW_SEC,
            max_lessons: 1,
            response_tx,
        })
        .await
        .unwrap();
        drop(response_rx.await.unwrap().expect("prepare"));

        assert_eq!(
            read(),
            AppendMark {
                tail_id: Some(a),
                appended: 1
            },
            "the tail is the re-read log's largest id"
        );
        shutdown(tx, handle).await;
    }

    // ── BZR-1241: PrepareCycle / CommitCycle ─────────────────────────────────

    #[cfg(unix)]
    const CYCLE_DATE: &str = "2026-05-28";

    #[cfg(unix)]
    fn eh_id(tail: &str) -> EventId {
        EventId::parse(&format!("evt_01ARZ3NDEKTSV4RRFFQ69G5{tail}")).unwrap()
    }

    /// Three `rust::eh` records from the hour before [`CYCLE_NOW_SEC`]: the
    /// cluster promotes and FA2, the newest, is its exemplar. Returns the ids
    /// in log order.
    #[cfg(unix)]
    fn seed_eh_store(root: &AgentRoot) -> Vec<EventId> {
        std::fs::create_dir_all(root.episodic_dir()).unwrap();
        let mut body = String::new();
        let mut ids = Vec::new();
        for (tail, hours, content) in [
            ("FA0", 3, "unwrap panicked in the handler"),
            ("FA1", 2, "unwrap panicked in the parser"),
            ("FA2", 1, "unwrap panicked in the loader"),
        ] {
            let id = eh_id(tail);
            body.push_str(&jsonl_line(&learning_with(
                &id,
                "rust::eh",
                content,
                CYCLE_NOW_SEC - hours * 3600,
            )));
            ids.push(id);
        }
        std::fs::write(root.episodic_jsonl(), body).unwrap();
        ids
    }

    #[cfg(unix)]
    /// A model body composed for `rust::eh`, the cluster [`seed_eh_store`]
    /// promotes.
    fn llm_body(content: &str, citations: &[&EventId]) -> ComposedBodies {
        ComposedBodies::single(
            "rust::eh",
            LessonBodySource::Llm {
                content: content.to_string(),
                prompt_version: crate::llm::VERSIONED_PROMPT_ID.to_string(),
                citations: citations.iter().map(|id| id.as_str().to_string()).collect(),
            },
        )
    }

    /// A record `handle_append` will stamp with the wall clock, which is after
    /// [`CYCLE_NOW_SEC`], so it counts in the cycle's windows at age 0.
    #[cfg(unix)]
    fn appended(skill: &str, content: &str, pain: f32, importance: f32) -> AgentLearning {
        AgentLearning {
            pain,
            importance,
            ..learning_with(&placeholder_id(), skill, content, CYCLE_NOW_SEC)
        }
    }

    #[cfg(unix)]
    fn read_lessons(root: &AgentRoot) -> crate::lessons::LessonsFile {
        crate::lessons::read_lessons_file(&root.lessons_md()).expect("LESSONS.md reads")
    }

    #[cfg(unix)]
    fn is_pinned(root: &AgentRoot, id: &EventId) -> bool {
        episodic::read_all(&root.episodic_jsonl())
            .unwrap()
            .iter()
            .find(|r| r.id == *id)
            .unwrap_or_else(|| panic!("{id} is in the log"))
            .pinned
    }

    /// Every path under `.agent/`, relative to it, with its bytes (`None` for a
    /// directory). The writer lock's stamp names its holder, so it is left out.
    #[cfg(unix)]
    fn agent_tree(root: &AgentRoot) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn walk(
            base: &Path,
            dir: &Path,
            out: &mut std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
        ) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                if path.is_dir() {
                    out.insert(rel, None);
                    walk(base, &path, out);
                } else {
                    out.insert(rel, Some(std::fs::read(&path).unwrap()));
                }
            }
        }
        let base = root.agent_dir();
        let mut out = std::collections::BTreeMap::new();
        walk(&base, &base, &mut out);
        out.remove(Path::new(".dreamd/writer.lock"));
        out
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prepare_then_commit_matches_the_in_process_cycle() {
        let actor_dir = tempfile::tempdir().unwrap();
        let actor_root = AgentRoot::new(actor_dir.path());
        seed_eh_store(&actor_root);
        let in_process_dir = tempfile::tempdir().unwrap();
        let in_process_root = AgentRoot::new(in_process_dir.path());
        seed_eh_store(&in_process_root);

        let (mut c, _tx, _lock) = open_coordinator(&actor_root);
        let prepared = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1).expect("prepare");
        assert!(
            !prepared.selected.is_empty(),
            "precondition: the store promotes"
        );
        c.handle_commit_cycle(
            prepared.ticket,
            CYCLE_DATE,
            ComposedBodies::default(),
            false,
        )
        .expect("commit");

        let lock = WriterLock::acquire(&in_process_root, WriterKind::Dream).unwrap();
        crate::dream_cycle::run_filesystem_phases(
            &in_process_root,
            lock.ledger(),
            CYCLE_NOW_SEC,
            CYCLE_DATE,
            true,
            false,
            false,
        )
        .await
        .expect("in-process cycle");

        let actor = agent_tree(&actor_root);
        assert!(
            actor.contains_key(Path::new("semantic/LESSONS.md")),
            "precondition: the cycle wrote a lesson; tree: {:?}",
            actor.keys().collect::<Vec<_>>()
        );
        assert_eq!(actor, agent_tree(&in_process_root));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn appends_land_between_prepare_and_commit() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let ids = seed_eh_store(&root);
        let (mut c, _tx, _lock) = open_coordinator(&root);

        let prepared = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1).expect("prepare");
        assert_eq!(
            prepared.selected.first().map(|s| s.cluster_key.as_str()),
            Some("rust::eh"),
            "precondition: the store promotes rust::eh"
        );
        // While the model "runs": one record in the selected cluster (pain 1,
        // so FA2 stays the exemplar) and one elsewhere.
        c.handle_append(
            appended("rust::eh", "unwrap in the cache", 1.0, 7.0),
            None,
            &AppendEvidence::in_process(),
        )
        .await
        .expect("append in the cluster");
        c.handle_append(
            appended("go::fmt", "gofmt on save", 6.0, 7.0),
            None,
            &AppendEvidence::in_process(),
        )
        .await
        .expect("append elsewhere");
        let log = std::fs::read(root.episodic_jsonl()).unwrap();
        let appended_lines: Vec<u8> = episodic::raw_lines(&log)[3..]
            .iter()
            .flat_map(|line| line.bytes.clone())
            .collect();

        c.handle_commit_cycle(
            prepared.ticket,
            CYCLE_DATE,
            llm_body("Return `?` instead of unwrapping.", &[&ids[0], &ids[1]]),
            false,
        )
        .expect("commit");

        let lessons = read_lessons(&root);
        assert_eq!(lessons.prompt_version, crate::llm::VERSIONED_PROMPT_ID);
        assert_eq!(
            lessons.lessons[0].content,
            "Return `?` instead of unwrapping."
        );
        let after = std::fs::read(root.episodic_jsonl()).unwrap();
        assert!(
            after.ends_with(&appended_lines),
            "the new log must end with the two appended lines; log:\n{}",
            String::from_utf8_lossy(&after)
        );
        assert!(is_pinned(&root, &ids[0]), "cited record FA0 is pinned");
        assert!(is_pinned(&root, &ids[1]), "cited record FA1 is pinned");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_second_prepare_while_a_ticket_is_live_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        seed_eh_store(&root);
        let (c, tx, _lock) = open_coordinator(&root);

        // Both are queued before the actor reads its inbox.
        let (first_tx, first_rx) = oneshot::channel();
        let (second_tx, second_rx) = oneshot::channel();
        for response_tx in [first_tx, second_tx] {
            tx.send(MemoryCoordinatorMsg::PrepareCycle {
                now_sec: CYCLE_NOW_SEC,
                max_lessons: 1,
                response_tx,
            })
            .await
            .unwrap();
        }
        let handle = tokio::spawn(c.run());

        let first = first_rx.await.unwrap();
        let second = second_rx.await.unwrap();
        assert!(first.is_ok(), "the first prepare gets a ticket: {first:?}");
        assert!(
            matches!(second, Err(CoordinatorError::CycleInProgress)),
            "the second prepare is refused while the first ticket is alive: {second:?}"
        );
        drop(first);
        shutdown(tx, handle).await;
    }

    #[cfg(unix)]
    #[test]
    fn dropping_the_ticket_frees_the_next_prepare() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        seed_eh_store(&root);
        let (mut c, _tx, _lock) = open_coordinator(&root);

        let first = c
            .handle_prepare_cycle(CYCLE_NOW_SEC, 1)
            .expect("first prepare");
        drop(first);
        let second = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1);
        assert!(
            second.is_ok(),
            "a dropped ticket frees the next prepare: {second:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_commit_that_fails_before_its_commit_point_frees_the_next_prepare() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        seed_eh_store(&root);
        std::fs::create_dir_all(root.lessons_md()).unwrap();
        let (mut c, _tx, _lock) = open_coordinator(&root);

        let prepared = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1).expect("prepare");
        let err = c
            .handle_commit_cycle(
                prepared.ticket,
                CYCLE_DATE,
                ComposedBodies::default(),
                false,
            )
            .expect_err("a directory at LESSONS.md fails the commit");
        assert_eq!(
            crate::wal::read_last_cycle_status(&root).unwrap(),
            "failed",
            "{err}"
        );

        std::fs::remove_dir(root.lessons_md()).unwrap();
        let prepared = c
            .handle_prepare_cycle(CYCLE_NOW_SEC + 1, 1)
            .expect("the next prepare runs");
        c.handle_commit_cycle(
            prepared.ticket,
            CYCLE_DATE,
            ComposedBodies::default(),
            false,
        )
        .expect("the next commit runs");
        assert!(root.lessons_md().is_file(), "LESSONS.md is a file");
        assert_eq!(
            crate::wal::read_last_cycle_status(&root).unwrap(),
            "complete"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepare_refuses_while_state_json_says_in_progress() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        seed_eh_store(&root);
        let (mut c, _tx, _lock) = open_coordinator(&root);
        // Written while the lock is held, so nothing resets it.
        std::fs::write(
            root.state_json(),
            b"{\"schema_version\":\"1.0\",\"last_dream_cycle_status\":\"in_progress\"}\n",
        )
        .unwrap();

        let result = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1);
        assert!(
            matches!(result, Err(CoordinatorError::CycleInProgress)),
            "got {result:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn commit_after_an_outside_replace_writes_the_deterministic_body() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let ids = seed_eh_store(&root);
        let (mut c, _tx, _lock) = open_coordinator(&root);

        let prepared = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1).expect("prepare");
        // A `git checkout` while the model runs: the same records plus one
        // more in the selected cluster.
        let extra = eh_id("FA3");
        let mut replacement = std::fs::read(root.episodic_jsonl()).unwrap();
        replacement.extend_from_slice(
            jsonl_line(&learning_with(
                &extra,
                "rust::eh",
                "unwrap panicked in the merge",
                CYCLE_NOW_SEC - 4 * 3600,
            ))
            .as_bytes(),
        );
        replace_by_rename(&root.episodic_jsonl(), &replacement);

        // The body would pass the gate: same cluster, cited ids still members.
        c.handle_commit_cycle(
            prepared.ticket,
            CYCLE_DATE,
            llm_body("Composed before the checkout.", &[&ids[0], &ids[1]]),
            false,
        )
        .expect("commit");

        assert_eq!(
            read_lessons(&root).prompt_version,
            crate::consolidation::DETERMINISTIC_PROMPT_ID
        );
        let after: Vec<EventId> = episodic::read_all(&root.episodic_jsonl())
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert!(
            after.contains(&extra),
            "the new log holds the replacement's extra record: {after:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn commit_after_an_in_place_rewrite_and_an_append_writes_the_deterministic_body() {
        use std::io::Write;
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let ids = seed_eh_store(&root);
        let (mut c, _tx, _lock) = open_coordinator(&root);
        let path = root.episodic_jsonl();

        let prepared = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1).expect("prepare");
        let before = std::fs::metadata(&path).unwrap();
        // While the model runs, an outside writer rewrites the log in place:
        // FA0 is gone and FX1 and FX2 are new, so the file is longer than
        // what Prepare read.
        let x1 = eh_id("FX1");
        let x2 = eh_id("FX2");
        let mut rewrite = String::new();
        for (id, content, hours) in [
            (&ids[1], "unwrap panicked in the parser", 2),
            (&ids[2], "unwrap panicked in the loader", 1),
            (&x1, "outside one, a longer line than the others", 1),
            (&x2, "outside two", 1),
        ] {
            rewrite.push_str(&jsonl_line(&learning_with(
                id,
                "rust::eh",
                content,
                CYCLE_NOW_SEC - hours * 3600,
            )));
        }
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.write_all(rewrite.as_bytes()).unwrap();
            f.sync_all().unwrap();
        }
        let rewritten = std::fs::metadata(&path).unwrap();
        assert_eq!(
            (rewritten.dev(), rewritten.ino()),
            (before.dev(), before.ino()),
            "precondition: the rewrite keeps the inode"
        );
        assert!(
            rewritten.len() > before.len(),
            "precondition: the rewrite is longer than what Prepare read"
        );

        // An append handles the outside change before the commit, so the
        // path, the inode and the length all match the actor's fd again. Only
        // the outside-change count tells Commit the prepared lines are stale.
        let added = c
            .handle_append(
                appended("go::fmt", "gofmt on save", 6.0, 7.0),
                None,
                &AppendEvidence::in_process(),
            )
            .await
            .expect("append")
            .id;
        c.handle_commit_cycle(
            prepared.ticket,
            CYCLE_DATE,
            llm_body("Composed before the rewrite.", &[&ids[1], &ids[2]]),
            false,
        )
        .expect("commit");

        let after: Vec<EventId> = episodic::read_all(&path)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(
            after,
            vec![ids[1].clone(), ids[2].clone(), x1, x2, added],
            "the commit plans over the log as it is now"
        );
        assert_eq!(
            read_lessons(&root).prompt_version,
            crate::consolidation::DETERMINISTIC_PROMPT_ID
        );
    }

    #[cfg(unix)]
    #[test]
    fn commit_with_another_ticket_is_refused_and_keeps_the_open_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        seed_eh_store(&root);
        let (mut c, _tx, _lock) = open_coordinator(&root);

        let prepared = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1).expect("prepare");
        let other = CycleTicket {
            id: prepared.ticket.id + 1,
            _lease: Arc::new(()),
        };
        let refused = c.handle_commit_cycle(other, CYCLE_DATE, ComposedBodies::default(), false);
        assert!(
            refused.is_err(),
            "another ticket must not commit this cycle: {refused:?}"
        );

        let committed = c.handle_commit_cycle(
            prepared.ticket,
            CYCLE_DATE,
            ComposedBodies::default(),
            false,
        );
        assert!(
            committed.is_ok(),
            "the real ticket still commits: {committed:?}"
        );
        assert!(root.lessons_md().exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_autosnap_holds_records_appended_during_the_compose() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        seed_eh_store(&root);
        let (mut c, _tx, _lock) = open_coordinator(&root);

        let prepared = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1).expect("prepare");
        let x = c
            .handle_append(
                appended("go::fmt", "landed mid-compose", 6.0, 7.0),
                None,
                &AppendEvidence::in_process(),
            )
            .await
            .expect("append")
            .id;
        c.handle_commit_cycle(
            prepared.ticket,
            CYCLE_DATE,
            ComposedBodies::default(),
            false,
        )
        .expect("commit");

        let objects: Vec<PathBuf> = std::fs::read_dir(root.branches_objects_dir())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(objects.len(), 1, "one autosnap object: {objects:?}");
        let snap_log =
            std::fs::read_to_string(objects[0].join("episodic/AGENT_LEARNINGS.jsonl")).unwrap();
        assert!(
            snap_log.contains(x.as_str()),
            "the autosnap's log holds {x}; it holds:\n{snap_log}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_does_not_wait_behind_a_prepared_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        seed_eh_store(&root);
        let (c, tx, _lock) = open_coordinator(&root);
        let handle = tokio::spawn(c.run());

        let (prepare_tx, prepare_rx) = oneshot::channel();
        tx.send(MemoryCoordinatorMsg::PrepareCycle {
            now_sec: CYCLE_NOW_SEC,
            max_lessons: 1,
            response_tx: prepare_tx,
        })
        .await
        .unwrap();
        let prepared = prepare_rx.await.unwrap().expect("prepare");

        let (sh_tx, sh_rx) = oneshot::channel();
        tx.send(MemoryCoordinatorMsg::Shutdown { response_tx: sh_tx })
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), sh_rx)
            .await
            .expect("Shutdown acks within 1 s while a cycle is prepared")
            .expect("shutdown ack");

        let (commit_tx, _commit_rx) = oneshot::channel();
        let sent = tx
            .send(MemoryCoordinatorMsg::CommitCycle {
                ticket: prepared.ticket,
                cycle_date: CYCLE_DATE.to_string(),
                bodies: ComposedBodies::default(),
                held: false,
                response_tx: commit_tx,
            })
            .await;
        assert!(sent.is_err(), "a commit after shutdown cannot be sent");
        handle.await.expect("coordinator joined");

        assert_ne!(
            crate::wal::read_last_cycle_status(&root).unwrap(),
            "in_progress"
        );
        let stage_root = root.dreamd_dir().join("stage");
        assert!(
            !stage_root.exists() || std::fs::read_dir(&stage_root).unwrap().next().is_none(),
            "no stage was opened"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepare_without_the_writer_lock_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        seed_eh_store(&root);
        let (_tx, rx) = mpsc::channel::<MemoryCoordinatorMsg>(8);
        let mut c =
            MemoryCoordinator::open_at(&root.episodic_jsonl(), root.project_root(), rx, None)
                .expect("open coord");

        let result = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1);
        assert!(result.is_err(), "got {result:?}");
        assert!(c.open_cycle.is_none(), "a refused prepare keeps no cycle");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn commit_gates_the_body_against_the_commit_selection() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let a_ids = seed_eh_store(&root);
        let (mut c, _tx, _lock) = open_coordinator(&root);

        let prepared = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1).expect("prepare");
        assert_eq!(
            prepared.selected.first().map(|s| s.cluster_key.as_str()),
            Some("rust::eh"),
            "precondition: A is the top cluster at prepare"
        );
        // While the model runs, cluster B lands with a larger salience sum.
        let mut b_ids = Vec::new();
        for content in ["open failed", "read failed", "write failed", "seek failed"] {
            let id = c
                .handle_append(
                    appended("py::io", content, 9.0, 9.0),
                    None,
                    &AppendEvidence::in_process(),
                )
                .await
                .expect("append")
                .id;
            b_ids.push(id);
        }
        let log = std::fs::read(root.episodic_jsonl()).unwrap();
        let commit_selection = crate::consolidation::select_lesson(
            &crate::consolidation::compute_promoted_clusters(
                &crate::plan::records(&episodic::raw_lines(&log)),
                CYCLE_NOW_SEC,
            ),
            CYCLE_NOW_SEC,
        )
        .expect("the log promotes");
        assert_eq!(
            commit_selection.cluster_key, "py::io",
            "precondition: B is the top cluster at commit"
        );

        c.handle_commit_cycle(
            prepared.ticket,
            CYCLE_DATE,
            llm_body("A lesson about rust::eh.", &[&a_ids[0], &a_ids[1]]),
            false,
        )
        .expect("commit");

        let lessons = read_lessons(&root);
        assert_eq!(lessons.cluster_key, "py::io");
        assert_eq!(
            lessons.prompt_version,
            crate::consolidation::DETERMINISTIC_PROMPT_ID
        );
        assert_eq!(
            lessons.citations,
            vec![commit_selection.exemplar_id.clone()]
        );
        assert!(
            b_ids
                .iter()
                .any(|id| id.as_str() == commit_selection.exemplar_id),
            "B's exemplar is one of B's records"
        );
        for id in &a_ids {
            assert!(!is_pinned(&root, id), "{id} (A) must not be pinned");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn outside_replace_with_a_torn_tail_gets_a_newline_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let jsonl = root.episodic_jsonl();
        let (tx, handle) = spawn_coordinator(root.project_root(), &jsonl).await;

        let valid = learning_with(&placeholder_id(), "git::merge", "merged in", CYCLE_NOW_SEC);
        let mut replacement = jsonl_line(&valid);
        replacement.push_str("{\"partial");
        replace_by_rename(&jsonl, replacement.as_bytes());

        let minted = append_via(&tx, sample_learning()).await;
        shutdown(tx, handle).await;

        let ids: Vec<EventId> = episodic::read_all(&jsonl)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, vec![valid.id, minted]);
        let body = std::fs::read_to_string(&jsonl).unwrap();
        assert!(body.contains("{\"partial\n"), "file holds:\n{body}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn outside_replace_raises_the_minter_floor() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let jsonl = root.episodic_jsonl();
        let (tx, handle) = spawn_coordinator(root.project_root(), &jsonl).await;

        let ahead = id_from_now(std::time::Duration::from_secs(3600), true);
        replace_by_rename(
            &jsonl,
            jsonl_line(&learning_with(
                &ahead,
                "git::merge",
                "an hour ahead",
                CYCLE_NOW_SEC,
            ))
            .as_bytes(),
        );

        let minted = append_via(&tx, sample_learning()).await;
        shutdown(tx, handle).await;

        assert!(
            minted > ahead,
            "{minted} must sort above the merged-in {ahead}"
        );
    }

    /// Seed one record, open, write `a` straight through the fd, then replace
    /// the path with the seed bytes plus `extra`, and confirm.
    #[cfg(unix)]
    fn confirm_after_replace(include_a: bool) -> usize {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let jsonl = root.episodic_jsonl();
        std::fs::create_dir_all(root.episodic_dir()).unwrap();
        let seed = learning_with(
            &id_from_now(std::time::Duration::from_secs(60), false),
            "rust::seed",
            "already there",
            CYCLE_NOW_SEC,
        );
        std::fs::write(&jsonl, jsonl_line(&seed)).unwrap();
        let (mut c, _tx, _lock) = open_coordinator(&root);

        let saved = std::fs::read(&jsonl).unwrap();
        let a = learning_with(
            &placeholder_id(),
            "rust::confirm",
            "acked append",
            CYCLE_NOW_SEC,
        );
        let w = episodic::append(&mut c.file, &a).unwrap();
        let mut replacement = saved;
        if include_a {
            replacement.extend_from_slice(jsonl_line(&a).as_bytes());
        }
        replace_by_rename(&jsonl, &replacement);
        c.confirm_landed(&a, w).unwrap();

        episodic::read_all(&jsonl)
            .unwrap()
            .iter()
            .filter(|r| r.id == a.id)
            .count()
    }

    #[cfg(unix)]
    #[test]
    fn replace_after_the_write_appends_the_line_again() {
        assert_eq!(confirm_after_replace(false), 1);
    }

    #[cfg(unix)]
    #[test]
    fn replace_after_the_write_does_not_duplicate_a_held_line() {
        assert_eq!(confirm_after_replace(true), 1);
    }

    // ── DRM-51: a coordinator stops once its store is replaced ──────────────

    /// What `git clean -fdX` does to `root`'s store, then a new writer taking
    /// the new store's lock. Returns that writer's lock.
    #[cfg(unix)]
    fn replace_store(root: &AgentRoot) -> WriterLock {
        std::fs::remove_dir_all(root.dreamd_dir()).expect("remove .agent/.dreamd/");
        WriterLock::acquire(root, WriterKind::Dream).expect("the new store's lock is free")
    }

    #[cfg(unix)]
    fn is_store_replaced(err: &CoordinatorError, root: &AgentRoot) -> bool {
        matches!(
            err,
            CoordinatorError::StoreReplaced(r)
                if r.dreamd_dir == root.dreamd_dir() && r.kind == WriterKind::Watch
        )
    }

    /// DRM-51 test 8: an append after the store was replaced is refused, and
    /// nothing under `.agent/` changes.
    #[cfg(unix)]
    #[tokio::test]
    async fn append_is_refused_once_the_store_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        seed_eh_store(&root);
        let (mut c, _tx, _old) = open_coordinator(&root);
        c.handle_append(
            appended("rust::eh", "before the clean", 6.0, 7.0),
            None,
            &AppendEvidence::in_process(),
        )
        .await
        .expect("an append before the clean lands");

        let _new = replace_store(&root);
        let before = agent_tree(&root);
        let err = c
            .handle_append(
                appended("rust::eh", "after the clean", 6.0, 7.0),
                None,
                &AppendEvidence::in_process(),
            )
            .await
            .expect_err("an append after the clean must be refused");

        assert!(is_store_replaced(&err, &root), "got {err:?}");
        assert_eq!(agent_tree(&root), before, "nothing was written");
    }

    /// DRM-51 test 9 (C6): a dedup hit writes nothing, so it still answers
    /// with the first append's id after the store was replaced.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dedup_hit_still_answers_after_the_store_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        seed_eh_store(&root);
        let (mut c, _tx, _old) = open_coordinator(&root);
        let first = c
            .handle_append(
                appended("rust::eh", "keyed append", 6.0, 7.0),
                Some("k1".to_string()),
                &AppendEvidence::in_process(),
            )
            .await
            .expect("first append");

        let _new = replace_store(&root);
        let before = agent_tree(&root);
        let again = c
            .handle_append(
                appended("rust::eh", "keyed append", 6.0, 7.0),
                Some("k1".to_string()),
                &AppendEvidence::in_process(),
            )
            .await
            .expect("a dedup hit still answers");

        assert!(again.deduplicated);
        assert_eq!(again.id, first.id);
        assert_eq!(agent_tree(&root), before, "nothing was written");
    }

    /// DRM-51 test 10: a dream cycle cannot start on a replaced store.
    #[cfg(unix)]
    #[test]
    fn prepare_is_refused_once_the_store_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        seed_eh_store(&root);
        let (mut c, _tx, _old) = open_coordinator(&root);

        let _new = replace_store(&root);
        let before = agent_tree(&root);
        let result = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1);

        match &result {
            Err(err) => assert!(is_store_replaced(err, &root), "got {err:?}"),
            Ok(_) => panic!("prepare must be refused; got {result:?}"),
        }
        assert_eq!(agent_tree(&root), before, "nothing was written");
    }

    /// DRM-51 test 11: a cycle prepared before the clean commits nothing, and
    /// the refusal is the coordinator's own, not a WAL error under another
    /// variant.
    #[cfg(unix)]
    #[test]
    fn commit_is_refused_once_the_store_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        seed_eh_store(&root);
        let (mut c, _tx, _old) = open_coordinator(&root);
        let prepared = c.handle_prepare_cycle(CYCLE_NOW_SEC, 1).expect("prepare");
        assert!(
            !prepared.selected.is_empty(),
            "precondition: the store promotes"
        );

        let _new = replace_store(&root);
        let before = agent_tree(&root);
        let result = c.handle_commit_cycle(
            prepared.ticket,
            CYCLE_DATE,
            ComposedBodies::default(),
            false,
        );

        match &result {
            Err(err) => assert!(is_store_replaced(err, &root), "got {err:?}"),
            Ok(_) => panic!("commit must be refused; got {result:?}"),
        }
        assert_eq!(agent_tree(&root), before, "nothing was written");
        assert!(!root.wal_path().exists(), "no WAL");
        assert!(!root.stage_dir().exists(), "no stage");
        assert!(!root.state_json().exists(), "no status");
        assert!(!root.lessons_md().exists(), "no lesson");
    }

    // ── DMD-145: several lessons per cycle ──────────────────────────────────

    /// [`seed_eh_store`] plus three `go::fmt` records, which promote too.
    #[cfg(unix)]
    fn seed_two_cluster_store(root: &AgentRoot) -> (Vec<EventId>, Vec<EventId>) {
        let eh = seed_eh_store(root);
        let mut body = std::fs::read_to_string(root.episodic_jsonl()).unwrap();
        let mut fmt = Vec::new();
        for (tail, hours) in [("FB0", 3), ("FB1", 2), ("FB2", 1)] {
            let id = eh_id(tail);
            body.push_str(&jsonl_line(&learning_with(
                &id,
                "go::fmt",
                "gofmt was not run",
                CYCLE_NOW_SEC - hours * 3600,
            )));
            fmt.push(id);
        }
        std::fs::write(root.episodic_jsonl(), body).unwrap();
        (eh, fmt)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_prepared_cycle_of_two_lessons_commits_a_section_for_each() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let (eh, fmt) = seed_two_cluster_store(&root);
        let (mut c, _tx, _lock) = open_coordinator(&root);

        let prepared = c.handle_prepare_cycle(CYCLE_NOW_SEC, 2).expect("prepare");
        let mut keys: Vec<&str> = prepared
            .selected
            .iter()
            .map(|s| s.cluster_key.as_str())
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["go::fmt", "rust::eh"]);

        let mut bodies = llm_body("Return `?` instead of unwrapping.", &[&eh[0], &eh[1]]);
        bodies.insert(
            "go::fmt",
            LessonBodySource::Llm {
                content: "Run gofmt on save.".to_string(),
                prompt_version: crate::llm::VERSIONED_PROMPT_ID.to_string(),
                citations: vec![fmt[0].as_str().to_string()],
            },
        );
        // A body for a cluster Prepare did not select is dropped.
        bodies.insert(
            "py::io",
            LessonBodySource::Llm {
                content: "never written".to_string(),
                prompt_version: crate::llm::VERSIONED_PROMPT_ID.to_string(),
                citations: Vec::new(),
            },
        );
        c.handle_commit_cycle(prepared.ticket, CYCLE_DATE, bodies, false)
            .expect("commit");

        let doc = crate::lessons::read_lessons_doc(&root.lessons_md()).expect("LESSONS.md reads");
        let mut contents: Vec<(&str, &str)> = doc
            .sections
            .iter()
            .map(|f| (f.cluster_key.as_str(), f.lessons[0].content.as_str()))
            .collect();
        contents.sort_unstable();
        assert_eq!(
            contents,
            vec![
                ("go::fmt", "Run gofmt on save."),
                ("rust::eh", "Return `?` instead of unwrapping."),
            ]
        );
        for id in [&eh[0], &eh[1], &fmt[0]] {
            assert!(is_pinned(&root, id), "{id} is cited and pinned");
        }
    }

    // DMD-250: trust label evidence at append.

    async fn append_with(
        tx: &mpsc::Sender<MemoryCoordinatorMsg>,
        learning: AgentLearning,
        key: Option<&str>,
        evidence: AppendEvidence,
    ) -> AppendOutcome {
        let (response_tx, response_rx) = oneshot::channel();
        tx.send(MemoryCoordinatorMsg::AppendLearning {
            learning,
            client_dedup_key: key.map(str::to_owned),
            evidence,
            response_tx,
        })
        .await
        .expect("send append");
        response_rx.await.expect("oneshot").expect("append ok")
    }

    /// Append `n` events through a coordinator that holds no lock, so they
    /// get no label line: a store written before labels, or by an older
    /// dreamd.
    async fn append_unlabelled(root: &AgentRoot, n: usize) -> Vec<EventId> {
        std::fs::create_dir_all(root.episodic_dir()).unwrap();
        let (tx, rx) = mpsc::channel::<MemoryCoordinatorMsg>(8);
        let c = MemoryCoordinator::open_at(&root.episodic_jsonl(), root.project_root(), rx, None)
            .unwrap();
        let task = tokio::spawn(c.run());
        let mut ids = Vec::new();
        for _ in 0..n {
            ids.push(append_via(&tx, sample_learning()).await);
        }
        drop(tx);
        task.await.unwrap();
        ids
    }

    /// Open under the writer lock the way `Supervisor::start` does.
    fn open_locked(
        root: &AgentRoot,
    ) -> (
        tokio::task::JoinHandle<()>,
        mpsc::Sender<MemoryCoordinatorMsg>,
        WriterLock,
    ) {
        let lock = WriterLock::acquire(root, WriterKind::Watch).expect("project writer lock");
        let (tx, rx) = mpsc::channel::<MemoryCoordinatorMsg>(8);
        let c = MemoryCoordinator::open(root, lock.ledger().clone(), rx, None).expect("open");
        (tokio::spawn(c.run()), tx, lock)
    }

    fn label_lines(root: &AgentRoot) -> Vec<crate::labels::LabelLine> {
        crate::labels::read_label_lines(&root.provenance_labels()).unwrap()
    }

    #[tokio::test]
    async fn labels_are_recorded_at_append_and_older_events_become_legacy() {
        use crate::labels::{Channel, ProjectTokenEvidence};
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let old = append_unlabelled(&root, 2).await;
        let log_before = std::fs::read(root.episodic_jsonl()).unwrap();

        let (task, tx, lock) = open_locked(&root);
        // The migration ran at open and changed no committed file.
        assert_eq!(std::fs::read(root.episodic_jsonl()).unwrap(), log_before);
        let socket = AppendEvidence::on(Channel::UnixSocket, ProjectTokenEvidence::Ok);
        let mut claims_daemon = sample_learning();
        claims_daemon.source_harness = "daemon".into();
        let a = append_with(&tx, claims_daemon, Some("k"), socket.clone()).await;
        // A retry of the same learning writes no event and no label line.
        let retry = append_with(
            &tx,
            {
                let mut l = sample_learning();
                l.source_harness = "daemon".into();
                l
            },
            Some("k"),
            socket.clone(),
        )
        .await;
        assert!(retry.deduplicated);
        let b = append_with(
            &tx,
            sample_learning(),
            None,
            socket.clone().with_caller(Some("legacy"), Some("web")),
        )
        .await;
        let c = append_with(
            &tx,
            sample_learning(),
            None,
            AppendEvidence::in_process().with_caller(Some("daemon"), None),
        )
        .await;
        drop(tx);
        task.await.unwrap();
        drop(lock);

        let lines = label_lines(&root);
        let got: Vec<(&str, &str, u32, Channel)> = lines
            .iter()
            .map(|l| (l.event_id.as_str(), l.label.as_str(), l.rank, l.channel))
            .collect();
        assert_eq!(
            got,
            vec![
                (old[0].as_str(), "legacy", 10, Channel::Migration),
                (old[1].as_str(), "legacy", 10, Channel::Migration),
                // A claimed harness never raises the label.
                (a.id.as_str(), "local_unverified", 20, Channel::UnixSocket),
                // A cap lowers it.
                (b.id.as_str(), "legacy", 10, Channel::UnixSocket),
                // A cap above the channel's label does not raise it.
                (c.id.as_str(), "local_unverified", 20, Channel::InProcess),
            ]
        );
        assert_eq!(lines[2].claimed_harness, "daemon");
        assert_eq!(lines[2].project_token, ProjectTokenEvidence::Ok);
        assert_eq!(
            lines[3].content_origin,
            Some(crate::labels::ContentOrigin::Web)
        );
        assert_eq!(lines[3].trust_cap.as_deref(), Some("legacy"));
        assert_eq!(lines[4].project_token, ProjectTokenEvidence::NotChecked);
    }

    // DMD-253: a registered client's MAC, checked by the writer.

    #[tokio::test]
    async fn a_valid_fresh_client_mac_reads_registered_client() {
        use crate::clients::{self, ClientAuth, ClientCheck, ClientClaim};
        use crate::labels::{Channel, ProjectTokenEvidence};
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        std::fs::create_dir_all(root.agent_dir()).unwrap();
        let key = clients::register(&root, "test-harness", 0).unwrap();
        let other = clients::register(&root, "cursor", 0).unwrap();
        let body = clients::sha256_hex(b"body");
        let signed = |key: &clients::ClientKey, counter: u64| ClientClaim {
            auth: ClientAuth {
                client_id: key.client_id.clone(),
                counter,
                mac: key.mac(counter, &body),
            },
            body_sha256: body.clone(),
        };
        let socket = AppendEvidence::on(Channel::UnixSocket, ProjectTokenEvidence::Ok);

        let (task, tx, lock) = open_locked(&root);
        let ok = |c| socket.clone().with_client(Some(c));
        append_with(&tx, sample_learning(), None, ok(signed(&key, 1))).await;
        // Replayed.
        append_with(&tx, sample_learning(), None, ok(signed(&key, 1))).await;
        // Valid, capped by the caller.
        append_with(
            &tx,
            sample_learning(),
            None,
            socket
                .clone()
                .with_caller(Some("legacy"), None)
                .with_client(Some(signed(&key, 2))),
        )
        .await;
        // Another client whose name is not the claimed harness.
        append_with(&tx, sample_learning(), None, ok(signed(&other, 1))).await;
        // In process, signed.
        append_with(
            &tx,
            sample_learning(),
            None,
            AppendEvidence::in_process().with_client(Some(signed(&key, 3))),
        )
        .await;
        // Unsigned.
        append_with(&tx, sample_learning(), None, socket.clone()).await;
        drop(tx);
        task.await.unwrap();
        drop(lock);

        let lines = label_lines(&root);
        let got: Vec<(&str, Option<ClientCheck>, Option<bool>)> = lines
            .iter()
            .map(|l| (l.label.as_str(), l.client_check, l.harness_mismatch))
            .collect();
        assert_eq!(
            got,
            vec![
                ("registered_client", Some(ClientCheck::Ok), Some(false)),
                ("local_unverified", Some(ClientCheck::Replayed), None),
                ("legacy", Some(ClientCheck::Ok), Some(false)),
                ("registered_client", Some(ClientCheck::Ok), Some(true)),
                ("registered_client", Some(ClientCheck::Ok), Some(false)),
                ("local_unverified", None, None),
            ]
        );
        assert_eq!(lines[0].client_id.as_deref(), Some(key.client_id.as_str()));
        assert_eq!(lines[0].client_name.as_deref(), Some("test-harness"));
        assert_eq!(lines[0].client_counter, Some(1));
        assert_eq!(lines[3].client_name.as_deref(), Some("cursor"));

        // A reopened writer remembers the highest accepted counter.
        let (task, tx, lock) = open_locked(&root);
        append_with(&tx, sample_learning(), None, ok(signed(&key, 3))).await;
        clients::revoke(&root, "test-harness", 1).unwrap();
        append_with(&tx, sample_learning(), None, ok(signed(&key, 9))).await;
        drop(tx);
        task.await.unwrap();
        drop(lock);
        let lines = label_lines(&root);
        let tail: Vec<Option<ClientCheck>> = lines[6..].iter().map(|l| l.client_check).collect();
        assert_eq!(
            tail,
            vec![Some(ClientCheck::Replayed), Some(ClientCheck::Revoked)]
        );
        assert!(lines[6..].iter().all(|l| l.label == "local_unverified"));
    }

    #[tokio::test]
    async fn migration_is_idempotent_and_never_labels_a_newer_event_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        append_unlabelled(&root, 1).await;
        let (task, tx, lock) = open_locked(&root);
        let labelled = append_via(&tx, sample_learning()).await;
        drop(tx);
        task.await.unwrap();
        drop(lock);

        // An event written after labels began, with no line of its own (an
        // older dreamd wrote it, or its line failed): it stays unlabelled.
        let late = append_unlabelled(&root, 1).await;
        let (task, tx, lock) = open_locked(&root);
        drop(tx);
        task.await.unwrap();
        drop(lock);

        let lines = label_lines(&root);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[1].event_id, labelled.as_str());
        assert!(lines.iter().all(|l| l.event_id != late[0].as_str()));
        let report = crate::labels::migrate_to_legacy(&root, 0, true).unwrap();
        assert_eq!(report.live_events, 3);
        assert_eq!(report.already_labelled, 2);
        assert_eq!(report.migrated, 0);
        assert_eq!(report.left_unlabelled, 1);
    }

    #[tokio::test]
    async fn a_label_line_that_cannot_be_written_never_refuses_the_append() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        std::fs::create_dir_all(root.episodic_dir()).unwrap();
        let (task, tx, lock) = open_locked(&root);
        // A directory where the label file should be: every write fails.
        std::fs::create_dir_all(root.provenance_labels()).unwrap();
        let id = append_via(&tx, sample_learning()).await;
        drop(tx);
        task.await.unwrap();
        drop(lock);
        let log = std::fs::read_to_string(root.episodic_jsonl()).unwrap();
        assert!(log.contains(id.as_str()));
    }
}

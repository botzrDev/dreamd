//! One memory-store interface, two adapters (BZR-173).
//!
//! [`MemoryStore`] is the seam every MCP tool call goes through: `search_nodes`
//! calls [`MemoryStore::recall_json`], `append_node` calls
//! [`MemoryStore::append`]. Two adapters implement it:
//!
//! * [`InProcessStore`] — the in-process path. Recall reads the project's Tantivy
//!   index through the handle pinned at construction — the one the coordinator
//!   indexes into — or, with none pinned, the session's shared
//!   `ProjectIndexMap` (one handle per root, never a per-call open; WEG-252).
//!   Append goes through
//!   [`LearnIngress::build_agent_learning`] and then `coordinator_tx.send().await`
//!   with no timeout.
//! * [`DaemonStore`] — the daemon proxy. HTTP-over-UDS on Unix (WEG-259),
//!   loopback TCP + `Authorization: Bearer` off Unix (AILAB-192). Same requests,
//!   same `X-Agent-Root` contract, same per-call connect on both transports.
//!   Each call has a deadline, `deadline_for(CallKind::Request)` (DRM-121).
//!
//! The HTTP handlers are not adapters. `GET /api/v1/recall` keeps its reader
//! pinned to the primary handle through `AppState::with_index_handle` and
//! shares only `recall_to_json`. `POST /api/v1/learn` keeps
//! `Supervisor::try_send` and its 503 on a full inbox; it shares only
//! [`LearnIngress`] and [`LearnResponse::from_append_outcome`].
//!
//! Wire shapes stay single-sited in [`crate::ingress`]: the recall envelope is
//! [`RecallIngress::to_json`], the learn body is [`LearnResponse`], and the
//! default `k` is [`crate::ingress::DEFAULT_RECALL_K`].
//!
//! A third store answers in a folder with no project store: on Unix,
//! `dreamd mcp` serves [`NotSetUpStore`] there in daemon and in-process mode
//! alike, and both tools answer [`not_set_up_message`] (DRM-101). It reads
//! nothing, writes nothing and calls no daemon.

#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::Mutex;

use bytes::Bytes;
use http_body_util::Full;
use tokio::sync::mpsc;

use crate::config::load_config;
use crate::coordinator::{CoordinatorError, MemoryCoordinatorMsg, MAX_LEARNING_LINE_BYTES};
use crate::daemon_client::{deadline_for, CallKind, DaemonTransportError};
use crate::ingress::{
    k_too_large_message, query_too_long_message, LearnIngress, LearnRequest, LearnResponse,
    RecallIngress, DEFAULT_SCORE, MAX_RECALL_K, MAX_RECALL_QUERY_BYTES,
};
use crate::recurrence::RecallReader;
use crate::AgentRoot;

#[cfg(not(unix))]
use crate::daemon_client::{AuthToken, DaemonEndpoint};
#[cfg(unix)]
use crate::server::index_map::{ProjectIndexMap, ProjectIndexMapConfig};
#[cfg(unix)]
use crate::server::tantivy_handle::{TantivyIndexHandle, DEFAULT_COMMIT_CADENCE};
#[cfg(unix)]
use crate::server::AppendMark;
#[cfg(unix)]
use crate::writer_lock::{WriterKind, WriterLock};

/// The empty recall envelope, returned when there is nothing readable.
const EMPTY_RESULTS: &str = r#"{"results":[]}"#;

/// Errors a [`MemoryStore`] call can return.
///
/// Three kinds, one per MCP error code the tool methods surface (BZR-1301):
/// arguments the caller can fix (`InvalidParams`, `-32602`), a request the
/// project's state refuses (`InvalidRequest`, `-32600`), and everything else
/// (`Internal`, `-32603`). The `Display` is the message alone, so the MCP
/// error carries it unchanged.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MemoryStoreError {
    /// The tool arguments are wrong: a bad `skill_action`, a score outside
    /// `0.0..=10.0`, a learning or query over its size limit, or any other
    /// `400` the daemon explains. MCP `-32602`.
    #[error("{0}")]
    InvalidParams(String),
    /// An unregistered project, a project path the daemon refuses
    /// (`X-Agent-Root`, DRM-102), a project config that does not load
    /// (DRM-103), a rejected content type, or an index that cannot be opened
    /// or searched. MCP `-32600`.
    #[error("{0}")]
    InvalidRequest(String),
    /// Coordinator, transport, or daemon failure. MCP `-32603`.
    #[error("{0}")]
    Internal(String),
}

impl MemoryStoreError {
    fn params(msg: impl Into<String>) -> Self {
        Self::InvalidParams(msg.into())
    }

    fn invalid(msg: impl Into<String>) -> Self {
        Self::InvalidRequest(msg.into())
    }

    fn internal(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }
}

/// One append, as either adapter receives it.
///
/// `pain` / `importance` are optional because MCP has always defaulted them
/// (to `5.0`, inside [`LearnIngress`]). `pinned` is carried for parity with
/// the HTTP wire body; MCP has no pinned argument and always sends `false`.
#[derive(Debug, Clone, PartialEq)]
pub struct AppendRequest {
    pub content: String,
    pub source_harness: String,
    pub skill_action: String,
    pub pain: Option<f64>,
    pub importance: Option<f64>,
    pub client_dedup_key: Option<String>,
    pub pinned: bool,
    /// The caller's cap on the event's trust label (DMD-250). Only lowers it.
    pub trust_cap: Option<String>,
    /// Caller-asserted content origin, recorded and never ranked (DMD-250).
    pub content_origin: Option<String>,
    /// The registered client's proof for this append (DMD-253), set by the
    /// MCP process that signs it. See [`LearnRequest::client_auth`].
    pub client_auth: Option<crate::clients::ClientAuth>,
    /// The SPEC v0.3 source pointer as sent (DMD-11). Checked by the writer
    /// ([`LearnIngress::source`]), in process or in the daemon.
    pub x_source: Option<serde_json::Value>,
}

impl AppendRequest {
    /// The [`LearnRequest`] body this append goes as: the fields as given, an
    /// omitted score as [`DEFAULT_SCORE`], a score JSON cannot carry as
    /// [`wire_score`] makes it. The daemon client sends it, and the client
    /// MAC covers its hash ([`crate::clients::body_sha256`]), so a signer and
    /// both writers hash the same bytes.
    #[must_use]
    pub fn learn_request(&self) -> LearnRequest {
        LearnRequest {
            pain: wire_score(self.pain.unwrap_or(DEFAULT_SCORE)),
            importance: wire_score(self.importance.unwrap_or(DEFAULT_SCORE)),
            pinned: self.pinned,
            skill_action: self.skill_action.clone(),
            source_harness: self.source_harness.clone(),
            content: self.content.clone(),
            client_dedup_key: self.client_dedup_key.clone(),
            trust_cap: self.trust_cap.clone(),
            content_origin: self.content_origin.clone(),
            client_auth: self.client_auth.clone(),
            x_source: self.x_source.clone(),
        }
    }

    /// The hash the client MAC covers for this append.
    #[must_use]
    pub fn body_sha256(&self) -> String {
        crate::clients::body_sha256(&self.learn_request())
    }

    /// The client claim a writer checks for this append, when it is signed.
    #[must_use]
    pub fn client_claim(&self) -> Option<crate::clients::ClientClaim> {
        self.client_auth
            .clone()
            .map(|auth| crate::clients::ClientClaim {
                auth,
                body_sha256: self.body_sha256(),
            })
    }
}

/// Recall and append behind one interface.
#[async_trait::async_trait]
pub trait MemoryStore: Send + Sync {
    /// Recall up to `k` hits for `query`, as the canonical
    /// `{"results":[...]}` JSON string. A `k` over [`MAX_RECALL_K`] is
    /// `InvalidParams` with [`k_too_large_message`] (DRM-109).
    async fn recall_json(&self, query: &str, k: u32) -> Result<String, MemoryStoreError>;

    /// [`Self::recall_json`] as the registered client `caller` (an id or a
    /// name) sees it: each hit's `trust.relayed` is set for that client
    /// (DMD-254). A caller that is not an active client of the project reads
    /// as none. The default ignores `caller`.
    async fn recall_json_as(
        &self,
        query: &str,
        k: u32,
        caller: Option<&str>,
    ) -> Result<String, MemoryStoreError> {
        let _ = caller;
        self.recall_json(query, k).await
    }

    /// [`Self::recall_json_as`] with an optional minimum trust label
    /// (DMD-130): hits whose label ranks below `min_trust` are left out
    /// before top-k, and the body gains a top-level `filtered` count. With
    /// `None` it is [`Self::recall_json_as`]. A store that cannot filter
    /// refuses a minimum instead of answering unfiltered.
    async fn recall_json_min(
        &self,
        query: &str,
        k: u32,
        caller: Option<&str>,
        min_trust: Option<crate::labels::Label>,
    ) -> Result<String, MemoryStoreError> {
        match min_trust {
            None => self.recall_json_as(query, k, caller).await,
            Some(_) => Err(MemoryStoreError::invalid(
                "min_trust is not supported by this memory store",
            )),
        }
    }

    /// [`Self::recall_json_min`] in a recall `mode` (DMD-10). With
    /// [`crate::RecallMode::Default`] it is [`Self::recall_json_min`].
    /// [`crate::RecallMode::Exact`] ranks by BM25 alone and also searches
    /// the decay archive; a store that cannot do that refuses it instead of
    /// answering in the default mode.
    async fn recall_json_mode(
        &self,
        query: &str,
        k: u32,
        caller: Option<&str>,
        min_trust: Option<crate::labels::Label>,
        mode: crate::RecallMode,
    ) -> Result<String, MemoryStoreError> {
        match mode {
            crate::RecallMode::Default => self.recall_json_min(query, k, caller, min_trust).await,
            crate::RecallMode::Exact => Err(MemoryStoreError::invalid(
                "mode=exact is not supported by this memory store",
            )),
        }
    }

    /// Durably append one learning.
    async fn append(&self, req: AppendRequest) -> Result<LearnResponse, MemoryStoreError>;
}

/// Run a BM25 × salience recall on `reader` and serialize it to the canonical
/// `{"results":[...]}` string. The single recall body shared by the in-process
/// adapter and `GET /api/v1/recall`; each caller chooses its own reader.
#[cfg(test)]
pub(crate) fn recall_to_json(
    reader: &RecallReader,
    query: &str,
    k: u32,
    now_sec: i64,
) -> tantivy::Result<String> {
    let (_, schema_fields) = crate::index::build_schema();
    let results = crate::recall(reader, &schema_fields, query, k as usize, now_sec)?;
    Ok(RecallIngress::to_json(results))
}

/// [`recall_to_json`] with each hit's `trust` computed over `root`'s store
/// (DMD-251). The hits and their order are the same. When the label inputs
/// cannot be read the hits go out without `trust` and a warning is logged:
/// a label never fails a recall.
///
/// `caller` names the registered client recalling (an id or a name); when it
/// is an active client of `root`'s project, each hit's `relayed` is set for
/// it (DMD-254). `mode` picks the ranking (DMD-10,
/// [`crate::collector::recall_in_mode`]).
#[allow(clippy::too_many_arguments)] // the recall inputs plus the mode (DMD-10)
pub(crate) fn recall_to_json_trusted(
    reader: &RecallReader,
    root: &AgentRoot,
    query: &str,
    k: u32,
    now_sec: i64,
    caller: Option<&str>,
    min_trust: Option<crate::labels::Label>,
    mode: crate::RecallMode,
) -> tantivy::Result<String> {
    let (_, schema_fields) = crate::index::build_schema();
    let search_k = crate::trust::filter::search_k(k as usize, min_trust);
    let results = crate::collector::recall_in_mode(
        reader,
        root,
        &schema_fields,
        query,
        search_k,
        &crate::collector::RecallExclusion::default(),
        now_sec,
        mode,
    )?;
    // DMD-129: how many lessons are held for review, never served.
    let withheld = crate::review::withheld(root);
    let index = match crate::trust::cached(root, now_sec) {
        Ok(index) => Some(index),
        Err(e) => {
            tracing::warn!(error = %e, "recall: trust labels could not be computed");
            None
        }
    };
    // DMD-130: with a minimum, keep the first `k` hits at or above it.
    let (results, filtered) = match min_trust {
        Some(min) => {
            let (kept, filtered) =
                crate::trust::filter::apply(results, k as usize, index.as_deref(), min);
            (kept, Some(filtered))
        }
        None => (results, None),
    };
    let caller = index
        .as_ref()
        .and_then(|_| crate::trust::registered_caller(root, caller));
    // DMD-11: each hit's source tier, computed now and never stored. A
    // tier never fails a recall: without the log the hits go out bare.
    let sources = match crate::sources::cached(root) {
        Ok(sources) => Some(sources),
        Err(e) => {
            tracing::warn!(error = %e, "recall: source tiers could not be computed");
            None
        }
    };
    Ok(RecallIngress::to_json_full(
        results,
        None,
        index.as_deref(),
        sources.as_deref(),
        caller.as_deref(),
        withheld,
        filtered,
    ))
}

// In-process adapter

/// The per-session Tantivy handle map an MCP server shares with its
/// [`InProcessStore`].
#[cfg(unix)]
pub(crate) type SharedIndexMap = Arc<Mutex<ProjectIndexMap<TantivyIndexHandle>>>;

/// A fresh, empty [`SharedIndexMap`].
#[cfg(unix)]
pub(crate) fn new_index_map() -> SharedIndexMap {
    Arc::new(Mutex::new(ProjectIndexMap::new(
        ProjectIndexMapConfig::default(),
    )))
}

/// In-process store: reads the on-disk index, writes through a local
/// coordinator.
///
/// | `agent_root` | `coordinator_tx` | recall            | append                 |
/// |--------------|------------------|-------------------|------------------------|
/// | `None`       | —                | `{"results":[]}`  | "no agent root" error  |
/// | `Some`       | `None`           | index read        | "no agent root" error  |
/// | `Some`       | `Some`           | index read        | `send().await`         |
///
/// With a [`PinnedIndex`], recall first commits the appends its coordinator
/// has made that the index has not committed, waiting at most one second
/// (BZR-1437). So a search finds every append acked before it.
///
/// The pinned index and the index map are Unix fields. Windows `dreamd mcp`
/// does not construct this store; it proxies to `dreamd watch`.
pub struct InProcessStore {
    agent_root: Option<AgentRoot>,
    coordinator_tx: Option<mpsc::Sender<MemoryCoordinatorMsg>>,
    /// The handle the coordinator indexes into, when there is one. Recall reads
    /// it before `index_map` and it is never evicted — the `AppState::primary`
    /// pattern.
    #[cfg(unix)]
    pinned: Option<PinnedIndex>,
    /// Shared with the owning MCP server. One IndexWriter per root per session
    /// (WEG-252); never open an index per recall. Used only with no `pinned`.
    #[cfg(unix)]
    index_map: SharedIndexMap,
}

/// The index a coordinator feeds, with that coordinator's append mark
/// (BZR-1437). Built by `MemoryMcpServer::with_coordinator_and_index`.
#[cfg(unix)]
pub struct PinnedIndex {
    pub(crate) index: Arc<TantivyIndexHandle>,
    /// What the coordinator has appended, counted before each append is acked.
    pub(crate) appends: Arc<Mutex<AppendMark>>,
}

impl InProcessStore {
    /// Build an in-process store. `pinned` is the index the coordinator's
    /// indexer writes to (`dreamd mcp`'s topology); with `None`, recall opens a
    /// handle lazily in `index_map`, the MCP session's map.
    pub fn new(
        agent_root: Option<AgentRoot>,
        coordinator_tx: Option<mpsc::Sender<MemoryCoordinatorMsg>>,
        #[cfg(unix)] pinned: Option<PinnedIndex>,
        #[cfg(unix)] index_map: SharedIndexMap,
    ) -> Self {
        Self {
            agent_root,
            coordinator_tx,
            #[cfg(unix)]
            pinned,
            #[cfg(unix)]
            index_map,
        }
    }

    /// Synchronous half of Unix recall. Reads the pinned handle when there is
    /// one. Otherwise the map lock is released before the search runs (the
    /// reader is an `Arc`-backed clone), and never lives across an `.await`; a
    /// map miss takes its own project writer lock for the open.
    #[cfg(unix)]
    fn recall_local(
        &self,
        root: &AgentRoot,
        query: &str,
        k: u32,
        caller: Option<&str>,
        min_trust: Option<crate::labels::Label>,
        mode: crate::RecallMode,
    ) -> Result<String, MemoryStoreError> {
        let reader = if let Some(pinned) = &self.pinned {
            pinned.index.reader().clone()
        } else {
            let mut map = self
                .index_map
                .lock()
                .map_err(|_| MemoryStoreError::internal("index map lock poisoned"))?;
            let handle = map
                .get_or_open(root.project_root(), |p| {
                    let root = AgentRoot::new(p.to_path_buf());
                    let lock = WriterLock::acquire(&root, WriterKind::Mcp).map_err(|e| {
                        crate::server::index_map::IndexError::WriterLock(e.to_string())
                    })?;
                    TantivyIndexHandle::open(&root, &lock, DEFAULT_COMMIT_CADENCE)
                })
                .map_err(|e| MemoryStoreError::invalid(format!("index open failed: {e}")))?;
            handle
                .check_store()
                .map_err(|e| MemoryStoreError::invalid(e.to_string()))?;
            handle.touch();
            handle.reader().clone()
        };
        let now_sec = chrono::Utc::now().timestamp();
        recall_to_json_trusted(&reader, root, query, k, now_sec, caller, min_trust, mode)
            .map_err(|e| MemoryStoreError::invalid(format!("recall failed: {e}")))
    }
}

#[async_trait::async_trait]
impl MemoryStore for InProcessStore {
    async fn recall_json(&self, query: &str, k: u32) -> Result<String, MemoryStoreError> {
        self.recall_json_min(query, k, None, None).await
    }

    async fn recall_json_as(
        &self,
        query: &str,
        k: u32,
        caller: Option<&str>,
    ) -> Result<String, MemoryStoreError> {
        self.recall_json_min(query, k, caller, None).await
    }

    async fn recall_json_min(
        &self,
        query: &str,
        k: u32,
        caller: Option<&str>,
        min_trust: Option<crate::labels::Label>,
    ) -> Result<String, MemoryStoreError> {
        self.recall_json_mode(query, k, caller, min_trust, crate::RecallMode::Default)
            .await
    }

    async fn recall_json_mode(
        &self,
        query: &str,
        k: u32,
        caller: Option<&str>,
        min_trust: Option<crate::labels::Label>,
        mode: crate::RecallMode,
    ) -> Result<String, MemoryStoreError> {
        // The same limits the daemon and its client apply (BZR-1301,
        // DRM-109), so one call gets one answer in both modes.
        if query.len() > MAX_RECALL_QUERY_BYTES {
            return Err(MemoryStoreError::params(query_too_long_message()));
        }
        if k > MAX_RECALL_K {
            return Err(MemoryStoreError::params(k_too_large_message()));
        }
        let Some(root) = &self.agent_root else {
            return Ok(EMPTY_RESULTS.to_string());
        };
        #[cfg(unix)]
        {
            // BZR-1437: commit the appends acked before this recall, if the
            // index has not, so the search sees them. Bounded; past the wait
            // it searches the last commit.
            if let Some(pinned) = &self.pinned {
                // DRM-51: before the flush, which would only be refused.
                pinned
                    .index
                    .check_store()
                    .map_err(|e| MemoryStoreError::invalid(e.to_string()))?;
                let appended = pinned
                    .appends
                    .lock()
                    .map_err(|_| MemoryStoreError::internal("append mark lock poisoned"))?
                    .appended;
                pinned.index.recall_flusher().commit_pending(appended).await;
            }
            self.recall_local(root, query, k, caller, min_trust, mode)
        }
        #[cfg(not(unix))]
        {
            let _ = (root, query, k, caller, min_trust, mode);
            Ok(EMPTY_RESULTS.to_string())
        }
    }

    async fn append(&self, req: AppendRequest) -> Result<LearnResponse, MemoryStoreError> {
        let (Some(agent_root), Some(coordinator_tx)) = (&self.agent_root, &self.coordinator_tx)
        else {
            return Err(MemoryStoreError::internal(
                "coordinator unavailable: no agent root found",
            ));
        };

        let config = load_config(agent_root.project_root()).map_err(|e| {
            MemoryStoreError::invalid(format!("{}: {e}", crate::daemon_client::CONFIG_LOAD_FAILED))
        })?;
        // ARCHITECTURE.md §9: the one ingress call for this path.
        let mut learning = LearnIngress::build_agent_learning(
            &req.content,
            &req.source_harness,
            &req.skill_action,
            req.pain,
            req.importance,
            config.redaction,
        )
        .map_err(|e| MemoryStoreError::params(e.to_string()))?;
        learning.pinned = req.pinned;
        // DMD-11: the pointer is checked after the scores, as in the daemon.
        learning.x_source = LearnIngress::source(req.x_source.as_ref())
            .map_err(|e| MemoryStoreError::params(e.to_string()))?
            .map(Box::new);

        // `send().await`, never `Supervisor::try_send`: the in-process path
        // waits for inbox room rather than shedding with a 503.
        let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
        coordinator_tx
            .send(MemoryCoordinatorMsg::AppendLearning {
                // DMD-250: this process holds the writer lock and writes in
                // process; the caller's fields can only lower the label.
                evidence: crate::labels::AppendEvidence::in_process()
                    .with_caller(req.trust_cap.as_deref(), req.content_origin.as_deref())
                    .with_client(req.client_claim()),
                learning,
                client_dedup_key: req.client_dedup_key,
                response_tx: resp_tx,
            })
            .await
            .map_err(|_| MemoryStoreError::internal("coordinator unavailable"))?;

        let outcome = resp_rx
            .await
            .map_err(|_| MemoryStoreError::internal("coordinator dropped"))?
            .map_err(|e| match e {
                CoordinatorError::PayloadTooLarge { .. } => {
                    MemoryStoreError::params(learning_too_large_message())
                }
                // DRM-51: project state no argument fixes.
                e @ CoordinatorError::StoreReplaced(_) => MemoryStoreError::invalid(e.to_string()),
                other => MemoryStoreError::internal(other.to_string()),
            })?;

        Ok(LearnResponse::from_append_outcome(&outcome))
    }
}

// No project store (DRM-101)

/// What both MCP tools answer in a folder with no project store (DRM-101).
/// `start` is where discovery began; `launcher` picks the setup command.
pub fn not_set_up_message(start: &std::path::Path, launcher: crate::launcher::Launcher) -> String {
    format!(
        "this folder is not set up for dreamd: there is no .agent/ store in {} or a folder \
         above it. Run `{}` in the project folder, then restart this MCP server.",
        start.display(),
        launcher.command("setup")
    )
}

/// The store a Unix `dreamd mcp` serves in a folder with no project store,
/// in daemon and in-process mode alike (DRM-101). `search_nodes` and
/// `append_node` both answer [`not_set_up_message`] as `InvalidRequest`
/// (`-32600`): the arguments are fine, and the project needs setting up.
/// Nothing is written and no daemon is called.
#[cfg(unix)]
pub struct NotSetUpStore {
    message: String,
}

#[cfg(unix)]
impl NotSetUpStore {
    /// The store for a `dreamd mcp` whose discovery started at `start`.
    pub fn new(start: &Path, launcher: crate::launcher::Launcher) -> Self {
        Self {
            message: not_set_up_message(start, launcher),
        }
    }
}

#[cfg(unix)]
#[async_trait::async_trait]
impl MemoryStore for NotSetUpStore {
    async fn recall_json(&self, _query: &str, _k: u32) -> Result<String, MemoryStoreError> {
        Err(MemoryStoreError::invalid(self.message.clone()))
    }

    async fn recall_json_min(
        &self,
        _query: &str,
        _k: u32,
        _caller: Option<&str>,
        _min_trust: Option<crate::labels::Label>,
    ) -> Result<String, MemoryStoreError> {
        Err(MemoryStoreError::invalid(self.message.clone()))
    }

    async fn append(&self, _req: AppendRequest) -> Result<LearnResponse, MemoryStoreError> {
        Err(MemoryStoreError::invalid(self.message.clone()))
    }
}

// Daemon adapter

/// Daemon-proxy store: every call is one HTTP request to the running daemon.
///
/// On Unix the transport is HTTP-over-UDS to `sock_path`, authenticated by
/// `SO_PEERCRED` on the server side. Off Unix it is HTTP/1 over loopback TCP
/// to an `endpoint` that `read_server_json` has already proven loopback, with
/// a bearer `token` the transport inserts. The token is never formatted into
/// an error message.
///
/// `agent_root_header` is the canonicalized project-root string sent as
/// `X-Agent-Root` (matches `resolve_project`'s server-side lookup). A root
/// ending in a space or tab is refused first, as `InvalidRequest`, and
/// nothing is sent, not even the version probe (DRM-161).
/// `not_registered` is the daemon's `404` answer for that store, built once
/// from the header and the launcher ([`not_registered_message`], DRM-107).
pub struct DaemonStore {
    #[cfg(unix)]
    sock_path: PathBuf,
    #[cfg(not(unix))]
    endpoint: DaemonEndpoint,
    #[cfg(not(unix))]
    token: AuthToken,
    agent_root_header: String,
    not_registered: String,
    /// Each call's deadline: `deadline_for(CallKind::Request)` (DRM-121).
    deadline: std::time::Duration,
    /// The daemon passed the version probe (DRM-122). Only a pass is kept, so
    /// a daemon fixed mid-session is probed again on the next call.
    version_ok: AtomicBool,
}

/// What a timed-out append adds to its error (DRM-121): the daemon may have
/// stored it before the deadline ran out.
pub const APPEND_MAY_HAVE_BEEN_WRITTEN: &str = "The append may have been written. Retry with the same client_dedup_key so it cannot be stored twice.";

impl DaemonStore {
    /// Unix: proxy over the daemon's UDS socket. `launcher` picks the
    /// command the `404` message names.
    #[cfg(unix)]
    pub fn uds(
        sock_path: PathBuf,
        agent_root_header: String,
        launcher: crate::launcher::Launcher,
    ) -> Self {
        Self {
            sock_path,
            not_registered: not_registered_message(&agent_root_header, launcher),
            agent_root_header,
            deadline: deadline_for(CallKind::Request),
            version_ok: AtomicBool::new(false),
        }
    }

    /// Off Unix: proxy over loopback TCP with a bearer credential.
    /// `launcher` picks the command the `404` message names.
    #[cfg(not(unix))]
    pub fn tcp(
        endpoint: DaemonEndpoint,
        token: AuthToken,
        agent_root_header: String,
        launcher: crate::launcher::Launcher,
    ) -> Self {
        Self {
            endpoint,
            token,
            not_registered: not_registered_message(&agent_root_header, launcher),
            agent_root_header,
            deadline: deadline_for(CallKind::Request),
            version_ok: AtomicBool::new(false),
        }
    }

    /// The same store with another deadline, so a test need not wait 30 s.
    #[cfg(test)]
    fn with_deadline(mut self, deadline: std::time::Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// Send the request `build` makes, with this project's token (DMD-131).
    ///
    /// The token is read from the store the request names; a client never
    /// mints one. When the daemon refuses the token and the store now holds a
    /// different one, which is the daemon minting it on that request, the
    /// request is built and sent once more with it.
    async fn send_for_project(
        &self,
        build: impl Fn() -> Result<hyper::Request<Full<Bytes>>, MemoryStoreError>,
        map_call: fn(DaemonTransportError) -> MemoryStoreError,
    ) -> Result<(hyper::StatusCode, Bytes), MemoryStoreError> {
        let root = std::path::Path::new(&self.agent_root_header);
        let mut req = build()?;
        let sent = self.attach_project_token(&mut req)?;
        let (status, body) = self.send(req, map_call).await?;
        if status == hyper::StatusCode::FORBIDDEN
            && crate::project_token::should_retry(&body, root, sent.as_deref())
        {
            let mut again = build()?;
            self.attach_project_token(&mut again)?;
            return self.send(again, map_call).await;
        }
        Ok((status, body))
    }

    /// Put this project's token on `req`, when its store has one, and return
    /// the value sent.
    fn attach_project_token(
        &self,
        req: &mut hyper::Request<Full<Bytes>>,
    ) -> Result<Option<String>, MemoryStoreError> {
        let root = std::path::Path::new(&self.agent_root_header);
        crate::project_token::attach(req, root).map_err(|e| {
            MemoryStoreError::invalid(format!(
                "could not read this project's daemon token at {}: {e}",
                crate::project_token::token_path(root).display()
            ))
        })
    }

    /// One request within [`Self::deadline`], after the version probe while
    /// no probe has passed (DRM-122). A failed probe is mapped by
    /// [`map_transport_error`] and the call is not sent. The call's own
    /// transport error goes through `map_call`, so `append` can tell a
    /// timeout apart.
    async fn send(
        &self,
        req: hyper::Request<Full<Bytes>>,
        map_call: fn(DaemonTransportError) -> MemoryStoreError,
    ) -> Result<(hyper::StatusCode, Bytes), MemoryStoreError> {
        if !self.version_ok.load(Ordering::Acquire) {
            #[cfg(unix)]
            let probe = crate::daemon_client::preflight_version(&self.sock_path).await;
            #[cfg(not(unix))]
            let probe =
                crate::daemon_client::preflight_version_tcp(&self.endpoint, &self.token).await;
            probe.map_err(map_transport_error)?;
            self.version_ok.store(true, Ordering::Release);
        }
        #[cfg(unix)]
        let sent = send_remote(&self.sock_path, req, self.deadline).await;
        #[cfg(not(unix))]
        let sent = send_remote_tcp(&self.endpoint, &self.token, req, self.deadline).await;
        sent.map_err(map_call)
    }
}

#[async_trait::async_trait]
impl MemoryStore for DaemonStore {
    async fn recall_json(&self, query: &str, k: u32) -> Result<String, MemoryStoreError> {
        self.recall_json_min(query, k, None, None).await
    }

    async fn recall_json_as(
        &self,
        query: &str,
        k: u32,
        caller: Option<&str>,
    ) -> Result<String, MemoryStoreError> {
        self.recall_json_min(query, k, caller, None).await
    }

    async fn recall_json_min(
        &self,
        query: &str,
        k: u32,
        caller: Option<&str>,
        min_trust: Option<crate::labels::Label>,
    ) -> Result<String, MemoryStoreError> {
        self.recall_json_mode(query, k, caller, min_trust, crate::RecallMode::Default)
            .await
    }

    async fn recall_json_mode(
        &self,
        query: &str,
        k: u32,
        caller: Option<&str>,
        min_trust: Option<crate::labels::Label>,
        mode: crate::RecallMode,
    ) -> Result<String, MemoryStoreError> {
        let (status, body) = self
            .send_for_project(
                || {
                    build_recall_request_mode(
                        query,
                        k,
                        caller,
                        min_trust,
                        mode,
                        &self.agent_root_header,
                    )
                },
                map_transport_error,
            )
            .await?;
        if status.is_success() {
            // The daemon already returns the canonical {"results":[...]} shape;
            // forward it verbatim.
            Ok(String::from_utf8_lossy(&body).into_owned())
        } else {
            Err(map_remote_status_error(status, &body, &self.not_registered))
        }
    }

    async fn append(&self, req: AppendRequest) -> Result<LearnResponse, MemoryStoreError> {
        let (status, body) = self
            .send_for_project(
                || build_learn_request(&req, &self.agent_root_header),
                append_transport_error,
            )
            .await?;
        if status.is_success() {
            // The daemon serialized this with `LearnResponse` too, so the
            // round trip is lossless.
            serde_json::from_slice(&body).map_err(|e| {
                MemoryStoreError::internal(format!("daemon learn response parse failed: {e}"))
            })
        } else {
            Err(map_remote_status_error(status, &body, &self.not_registered))
        }
    }
}

impl DaemonStore {
    /// Send one capture to the daemon (`POST /api/v1/capture`, DMD-101),
    /// which stores it with the same code an in-process capture runs.
    pub async fn capture(
        &self,
        body: &crate::captures::CaptureBody,
    ) -> Result<crate::captures::Observation, MemoryStoreError> {
        let (status, resp) = self
            .send_for_project(
                || build_capture_request(body, &self.agent_root_header),
                append_transport_error,
            )
            .await?;
        if status.is_success() {
            serde_json::from_slice(&resp).map_err(|e| {
                MemoryStoreError::internal(format!("daemon capture response parse failed: {e}"))
            })
        } else {
            Err(map_remote_status_error(status, &resp, &self.not_registered))
        }
    }
}

/// Build `POST /api/v1/capture` with `X-Agent-Root` and a JSON
/// [`crate::captures::CaptureBody`]. A root ending in a space or tab is
/// refused first, as for learn (DRM-161).
pub(crate) fn build_capture_request(
    body: &crate::captures::CaptureBody,
    agent_root_header: &str,
) -> Result<hyper::Request<Full<Bytes>>, MemoryStoreError> {
    if let Some(msg) = crate::daemon_client::agent_root_header_refusal(agent_root_header) {
        return Err(MemoryStoreError::invalid(msg));
    }
    let bytes = serde_json::to_vec(body)
        .map_err(|e| MemoryStoreError::internal(format!("serialize capture failed: {e}")))?;
    hyper::Request::builder()
        .method(hyper::Method::POST)
        .uri("/api/v1/capture")
        .header(hyper::header::HOST, "localhost")
        .header("x-agent-root", agent_root_header)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(bytes)))
        .map_err(|e| MemoryStoreError::internal(format!("build capture request failed: {e}")))
}

/// Percent-encode a query-string value (RFC 3986 unreserved set passes
/// through; everything else becomes `%XX`). Inlined rather than pulling a
/// URL-encoding crate: the daemon proxy depends only on hyper, http-body-util
/// and bytes.
///
/// Cfg-free: byte arithmetic on a string, shared by both remote transports.
fn percent_encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Build `GET /api/v1/recall?q=<url-encoded>&k=<k>` with the `X-Agent-Root`
/// header. Pure (no socket, no async) so it can be unit-tested directly, and
/// cfg-free so the UDS and loopback-TCP transports send byte-identical requests.
///
/// A query over [`MAX_RECALL_QUERY_BYTES`] is refused before anything is
/// built, with the daemon's `414` message (BZR-1301). Below that limit the
/// encoded URI always fits the `http` crate's 65,534 bytes. A `k` over
/// [`MAX_RECALL_K`] is refused the same way, with the daemon's `400` message
/// (DRM-109), so nothing is sent that the daemon would refuse. A root ending
/// in a space or tab is refused first, before the query and `k`, as
/// `InvalidRequest` (DRM-161).
#[cfg(test)]
pub(crate) fn build_recall_request(
    query: &str,
    k: u32,
    agent_root_header: &str,
) -> Result<hyper::Request<Full<Bytes>>, MemoryStoreError> {
    build_recall_request_as(query, k, None, agent_root_header)
}

/// [`build_recall_request`] with `&client=<caller>` added when there is a
/// caller (DMD-254), so the daemon sets each hit's `relayed` for it. With no
/// caller the request is byte-identical to [`build_recall_request`].
#[cfg(test)]
pub(crate) fn build_recall_request_as(
    query: &str,
    k: u32,
    caller: Option<&str>,
    agent_root_header: &str,
) -> Result<hyper::Request<Full<Bytes>>, MemoryStoreError> {
    build_recall_request_min(query, k, caller, None, agent_root_header)
}

/// [`build_recall_request_as`] with `&min_trust=<label>` added when there is
/// a minimum (DMD-130). With none the request is byte-identical to
/// [`build_recall_request_as`].
#[cfg(test)]
pub(crate) fn build_recall_request_min(
    query: &str,
    k: u32,
    caller: Option<&str>,
    min_trust: Option<crate::labels::Label>,
    agent_root_header: &str,
) -> Result<hyper::Request<Full<Bytes>>, MemoryStoreError> {
    build_recall_request_mode(
        query,
        k,
        caller,
        min_trust,
        crate::RecallMode::Default,
        agent_root_header,
    )
}

/// [`build_recall_request_min`] with `&mode=exact` added for exact recall
/// (DMD-10). In the default mode the request is byte-identical to
/// [`build_recall_request_min`].
pub(crate) fn build_recall_request_mode(
    query: &str,
    k: u32,
    caller: Option<&str>,
    min_trust: Option<crate::labels::Label>,
    mode: crate::RecallMode,
    agent_root_header: &str,
) -> Result<hyper::Request<Full<Bytes>>, MemoryStoreError> {
    if let Some(msg) = crate::daemon_client::agent_root_header_refusal(agent_root_header) {
        return Err(MemoryStoreError::invalid(msg));
    }
    if query.len() > MAX_RECALL_QUERY_BYTES {
        return Err(MemoryStoreError::params(query_too_long_message()));
    }
    if k > MAX_RECALL_K {
        return Err(MemoryStoreError::params(k_too_large_message()));
    }
    let mut uri = format!("/api/v1/recall?q={}&k={k}", percent_encode_query(query));
    if let Some(caller) = caller.map(str::trim).filter(|c| !c.is_empty()) {
        uri.push_str("&client=");
        uri.push_str(&percent_encode_query(caller));
    }
    if let Some(min) = min_trust {
        uri.push_str("&min_trust=");
        uri.push_str(min.as_str());
    }
    if mode == crate::RecallMode::Exact {
        uri.push_str("&mode=exact");
    }
    hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri(uri)
        .header(hyper::header::HOST, "localhost")
        .header("x-agent-root", agent_root_header)
        .body(Full::new(Bytes::new()))
        .map_err(|e| MemoryStoreError::internal(format!("build recall request failed: {e}")))
}

/// Build `POST /api/v1/learn` with `X-Agent-Root`, `Content-Type:
/// application/json`, and a [`LearnRequest`] body: the type the daemon
/// deserializes. The dedup key travels in the body, never as
/// `X-Client-Dedup-Key`, so a key with `\n` or non-ASCII characters works as
/// it does in process (DRM-106).
///
/// The daemon runs the one ingress call on arrival
/// ([`LearnIngress::build_agent_learning`]: `skill_action`, then `pain`, then
/// `importance`, then redaction), so both modes answer a bad append the same
/// way (DRM-104). The client converts nothing: the fields go as given, `f64`
/// scores included, and an omitted score is [`DEFAULT_SCORE`], as in process.
/// It refuses no field: a score JSON cannot carry goes as [`wire_score`] makes
/// it. The daemon mints `id` and `timestamp`. Pure: unit-tested directly, and
/// cfg-free — see [`build_recall_request`]. A root ending in a space or tab is
/// refused first, as `InvalidRequest` (DRM-161).
pub(crate) fn build_learn_request(
    req: &AppendRequest,
    agent_root_header: &str,
) -> Result<hyper::Request<Full<Bytes>>, MemoryStoreError> {
    if let Some(msg) = crate::daemon_client::agent_root_header_refusal(agent_root_header) {
        return Err(MemoryStoreError::invalid(msg));
    }
    let body = serde_json::to_vec(&req.learn_request())
        .map_err(|e| MemoryStoreError::internal(format!("serialize learning failed: {e}")))?;

    hyper::Request::builder()
        .method(hyper::Method::POST)
        .uri("/api/v1/learn")
        .header(hyper::header::HOST, "localhost")
        .header("x-agent-root", agent_root_header)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body)))
        .map_err(|e| MemoryStoreError::internal(format!("build learn request failed: {e}")))
}

/// A score as it goes over the wire: `v` when it is finite, else `f64::MAX`.
///
/// JSON has no infinity or NaN. Send the largest finite `f64` instead: the
/// daemon's one ingress call refuses it in its own order, with the message
/// in-process gives for the original value (DRM-104). `f64::MAX` survives the
/// JSON round trip exactly, and it is out of range, as every non-finite score
/// is in process.
fn wire_score(v: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        f64::MAX
    }
}

/// Label for a `400` whose body is not the daemon's `{"error": …}` envelope.
const DAEMON_REJECTED_400: &str = "daemon rejected the request (HTTP 400)";

/// The daemon-mode answer to a 404 (DRM-107): the daemon serves only
/// registered stores, and a clone or worktree is a new path. The daemon's
/// only `404` on these routes is a registry miss. `root` is the store folder
/// the call was for (the `X-Agent-Root` header); `launcher` picks the `init`
/// command.
pub fn not_registered_message(root: &str, launcher: crate::launcher::Launcher) -> String {
    format!(
        "the store in {root} is not registered with the running daemon. Run `{init}` in \
         {root} once: it registers the existing store without changing its files (a clone \
         or a worktree is not registered until then), and the next call works without a \
         restart.",
        init = launcher.command("init"),
    )
}

/// The one message for a learning over the JSONL line cap, in both modes
/// (BZR-1301): the daemon client's `413` arm and the in-process store's
/// `PayloadTooLarge`.
pub(crate) fn learning_too_large_message() -> String {
    format!("learning exceeds {MAX_LEARNING_LINE_BYTES} bytes as a JSONL line; shorten content")
}

/// The daemon's own message: `Some` only when `body` is a JSON object whose
/// `error` member is a string that is not blank. The string is returned as
/// is. Parsed through `Value` because a derived struct would also accept a
/// JSON array.
fn daemon_error_message(body: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let msg = value.get("error")?.as_str()?;
    (!msg.trim().is_empty()).then(|| msg.to_owned())
}

/// Map a non-success daemon HTTP status to a [`MemoryStoreError`]. Never
/// panics. Cfg-free: one status table for both transports, so a Windows
/// client and a Unix client explain the same 404 the same way (BZR-1301).
/// `not_registered` is the store's [`not_registered_message`], which only the
/// caller knows (DRM-107).
///
/// | Status | `message` | Kind |
/// |---|---|---|
/// | 400 | an `X-Agent-Root …` string, as is | `InvalidRequest` |
/// | 400 | any other `error` string, or [`DAEMON_REJECTED_400`] for any other body | `InvalidParams` |
/// | 403 | an `X-Dreamd-Project-Token …` string, as is (DMD-131) | `InvalidRequest` |
/// | 404 | `not_registered`, the store's [`not_registered_message`] | `InvalidRequest` |
/// | 413 | [`learning_too_large_message`] | `InvalidParams` |
/// | 414 | [`query_too_long_message`] | `InvalidParams` |
/// | 415 | `content-type rejected (defensive)` | `InvalidRequest` |
/// | 500 | a `config load failed: …` string, as is | `InvalidRequest` |
/// | other | `daemon error {status}: {body}` | `Internal` |
///
/// 413 comes only from learn and 414 only from recall, and hyper's own `414`
/// has an empty body, so both ignore the body.
fn map_remote_status_error(
    status: hyper::StatusCode,
    body: &Bytes,
    not_registered: &str,
) -> MemoryStoreError {
    match status.as_u16() {
        400 => match daemon_error_message(body) {
            Some(msg) if msg.starts_with(crate::daemon_client::AGENT_ROOT_REJECTED_PREFIX) => {
                MemoryStoreError::invalid(msg)
            }
            Some(msg) => MemoryStoreError::params(msg),
            None => MemoryStoreError::params(DAEMON_REJECTED_400.to_owned()),
        },
        403 => match daemon_error_message(body) {
            Some(msg) if msg.starts_with(crate::project_token::PROJECT_TOKEN_REFUSED_PREFIX) => {
                MemoryStoreError::invalid(msg)
            }
            _ => remote_internal(status, body),
        },
        404 => MemoryStoreError::invalid(not_registered),
        413 => MemoryStoreError::params(learning_too_large_message()),
        414 => MemoryStoreError::params(query_too_long_message()),
        415 => MemoryStoreError::invalid("content-type rejected (defensive)"),
        500 => match daemon_error_message(body) {
            Some(msg) if msg.starts_with(crate::daemon_client::CONFIG_LOAD_FAILED) => {
                MemoryStoreError::invalid(msg)
            }
            _ => remote_internal(status, body),
        },
        _ => remote_internal(status, body),
    }
}

/// The `Internal` text for a daemon status with no mapping of its own.
fn remote_internal(status: hyper::StatusCode, body: &Bytes) -> MemoryStoreError {
    MemoryStoreError::internal(format!(
        "daemon error {status}: {}",
        String::from_utf8_lossy(body)
    ))
}

/// Map a transport failure to the stage that failed. Never includes a token.
/// A version mismatch is the sentence alone (BZR-1519): it names its own fix.
/// A timed-out call is its own sentence, which names the socket (DRM-121).
fn map_transport_error(e: DaemonTransportError) -> MemoryStoreError {
    let stage = match e {
        DaemonTransportError::Unreachable | DaemonTransportError::Connect(_) => "connect",
        DaemonTransportError::Handshake(_) => "handshake",
        DaemonTransportError::Send(_) => "request",
        DaemonTransportError::ReadBody(_) => "response read",
        DaemonTransportError::VersionMismatch(msg) => return MemoryStoreError::internal(msg),
        DaemonTransportError::TimedOut { .. } => return MemoryStoreError::internal(e.to_string()),
    };
    MemoryStoreError::internal(format!("daemon {stage} failed: {e:?}"))
}

/// [`map_transport_error`] for an append. A timed-out append may have reached
/// the daemon, so its error adds [`APPEND_MAY_HAVE_BEEN_WRITTEN`] (DRM-121).
fn append_transport_error(e: DaemonTransportError) -> MemoryStoreError {
    let timed_out = matches!(e, DaemonTransportError::TimedOut { .. });
    match map_transport_error(e) {
        MemoryStoreError::Internal(msg) if timed_out => {
            MemoryStoreError::Internal(format!("{msg} {APPEND_MAY_HAVE_BEEN_WRITTEN}"))
        }
        other => other,
    }
}

/// Open a fresh HTTP-over-UDS connection to the daemon, send one request, and
/// collect the response into `(status, body)` within `deadline`. Per-call
/// connect (no pooling): MCP tool calls are infrequent, so a pool would hold
/// idle connections for nothing (WEG-78-A).
#[cfg(unix)]
async fn send_remote(
    sock_path: &Path,
    req: hyper::Request<Full<Bytes>>,
    deadline: std::time::Duration,
) -> Result<(hyper::StatusCode, Bytes), DaemonTransportError> {
    crate::daemon_client::send_one_within(sock_path, req, deadline).await
}

/// Loopback-TCP sibling of `send_remote` (AILAB-192). The credential is
/// inserted by [`crate::daemon_client::send_one_tcp_within`], not here, so no
/// request-building site can forget it.
#[cfg(not(unix))]
async fn send_remote_tcp(
    endpoint: &DaemonEndpoint,
    token: &AuthToken,
    req: hyper::Request<Full<Bytes>>,
    deadline: std::time::Duration,
) -> Result<(hyper::StatusCode, Bytes), DaemonTransportError> {
    crate::daemon_client::send_one_tcp_within(endpoint, token, req, deadline).await
}

/// A store behind an `Arc`, as the MCP server holds it.
pub type SharedMemoryStore = Arc<dyn MemoryStore>;

#[cfg(test)]
mod tests {
    use super::*;

    /// DMD-250: the caller's label fields go to the daemon in the body, and
    /// an append without them sends the same body as before.
    #[test]
    fn learn_body_carries_label_fields_only_when_set() {
        let mut req = AppendRequest {
            x_source: None,
            content: "c".into(),
            source_harness: "h".into(),
            skill_action: "rust::x".into(),
            pain: None,
            importance: None,
            client_dedup_key: None,
            pinned: false,
            trust_cap: None,
            content_origin: None,
            client_auth: None,
        };
        let body = |r: &AppendRequest| {
            let built = build_learn_request(r, "/p").unwrap();
            let bytes = futures_body(built);
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        let plain = body(&req);
        assert!(plain.get("trust_cap").is_none());
        assert!(plain.get("content_origin").is_none());
        req.trust_cap = Some("legacy".into());
        req.content_origin = Some("web".into());
        let labelled = body(&req);
        assert_eq!(labelled["trust_cap"], "legacy");
        assert_eq!(labelled["content_origin"], "web");
    }

    fn futures_body(req: hyper::Request<Full<Bytes>>) -> Vec<u8> {
        use http_body_util::BodyExt;
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(req.into_body().collect())
            .unwrap()
            .to_bytes()
            .to_vec()
    }

    /// Records what it was given and answers with canned values. No daemon,
    /// no index, no coordinator.
    struct StubStore {
        recall_body: String,
        append_response: (String, String, bool),
        seen_query: std::sync::Mutex<Option<(String, u32)>>,
        seen_append: std::sync::Mutex<Option<AppendRequest>>,
    }

    #[async_trait::async_trait]
    impl MemoryStore for StubStore {
        async fn recall_json(&self, query: &str, k: u32) -> Result<String, MemoryStoreError> {
            *self.seen_query.lock().unwrap() = Some((query.to_string(), k));
            Ok(self.recall_body.clone())
        }

        async fn append(&self, req: AppendRequest) -> Result<LearnResponse, MemoryStoreError> {
            *self.seen_append.lock().unwrap() = Some(req);
            let (id, timestamp, deduplicated) = self.append_response.clone();
            Ok(LearnResponse {
                id,
                timestamp,
                deduplicated,
            })
        }
    }

    #[tokio::test]
    async fn stub_store_round_trips_recall_and_append_through_the_trait() {
        let stub = Arc::new(StubStore {
            recall_body: r#"{"results":[{"content":"stub hit"}]}"#.to_string(),
            append_response: (
                "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string(),
                "2026-09-24T00:00:00+00:00".to_string(),
                false,
            ),
            seen_query: std::sync::Mutex::new(None),
            seen_append: std::sync::Mutex::new(None),
        });
        let store: SharedMemoryStore = stub.clone();

        let body = store.recall_json("rust tokio", 3).await.expect("recall");
        assert_eq!(body, r#"{"results":[{"content":"stub hit"}]}"#);
        assert_eq!(
            *stub.seen_query.lock().unwrap(),
            Some(("rust tokio".to_string(), 3))
        );

        let req = AppendRequest {
            x_source: None,
            content: "stub content".to_string(),
            source_harness: "test-harness".to_string(),
            skill_action: "rust::test".to_string(),
            pain: Some(6.0),
            importance: None,
            client_dedup_key: Some("dedup-1".to_string()),
            pinned: false,
            trust_cap: None,
            content_origin: None,
            client_auth: None,
        };
        let resp = store.append(req.clone()).await.expect("append");
        assert_eq!(resp.id, "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert_eq!(resp.timestamp, "2026-09-24T00:00:00+00:00");
        assert!(!resp.deduplicated);
        assert_eq!(*stub.seen_append.lock().unwrap(), Some(req));
    }

    /// DRM-101 test 5: with no project store, both tools answer the exact
    /// not-set-up message as `InvalidRequest`, and the command it names follows
    /// the launcher.
    #[cfg(unix)]
    #[tokio::test]
    async fn not_set_up_store_refuses_both_tools() {
        use crate::launcher::Launcher;
        let start = Path::new("/work/r02");
        let expected = "this folder is not set up for dreamd: there is no .agent/ store in \
                        /work/r02 or a folder above it. Run `dreamd setup` in the project \
                        folder, then restart this MCP server.";
        let store = NotSetUpStore::new(start, Launcher::Binary);
        assert_eq!(
            store.recall_json("rust tokio", 5).await.unwrap_err(),
            MemoryStoreError::InvalidRequest(expected.to_string())
        );
        let req = AppendRequest {
            x_source: None,
            content: "a learning".to_string(),
            source_harness: "test-harness".to_string(),
            skill_action: "rust::test".to_string(),
            pain: None,
            importance: None,
            client_dedup_key: None,
            pinned: false,
            trust_cap: None,
            content_origin: None,
            client_auth: None,
        };
        assert_eq!(
            store.append(req.clone()).await.unwrap_err(),
            MemoryStoreError::InvalidRequest(expected.to_string())
        );

        let npx = NotSetUpStore::new(start, Launcher::Npx);
        for err in [
            npx.recall_json("q", 1).await.unwrap_err(),
            npx.append(req).await.unwrap_err(),
        ] {
            let MemoryStoreError::InvalidRequest(msg) = err else {
                panic!("not InvalidRequest: {err:?}");
            };
            assert!(
                msg.contains("Run `npx -y dreamd-mcp setup` in the project folder"),
                "{msg}"
            );
        }
    }

    // ── BZR-1301: daemon status map and the client's checks ─────────────────

    fn status(code: u16) -> hyper::StatusCode {
        hyper::StatusCode::from_u16(code).expect("valid status")
    }

    /// The store folder the status-map tests' client is for.
    const MAP_ROOT: &str = "/r/proj";

    fn map(code: u16, body: &[u8]) -> MemoryStoreError {
        map_remote_status_error(
            status(code),
            &Bytes::copy_from_slice(body),
            &not_registered_message(MAP_ROOT, crate::launcher::Launcher::Binary),
        )
    }

    /// Test 1: a 400 carries the daemon's own `error` string, unchanged.
    #[test]
    fn status_400_forwards_the_daemon_error_string() {
        assert_eq!(
            map(
                400,
                br#"{"error":"invalid skill_action: segment contains characters outside [a-z0-9_]"}"#
            ),
            MemoryStoreError::InvalidParams(
                "invalid skill_action: segment contains characters outside [a-z0-9_]".to_string()
            )
        );
        assert_eq!(
            map(400, br#"{"error":" padded "}"#),
            MemoryStoreError::InvalidParams(" padded ".to_string()),
            "the string is returned as is, not trimmed"
        );
    }

    /// Test 2 (DRM-102 test 5): a score 400 is forwarded as `InvalidParams`.
    #[test]
    fn status_400_forwards_score_strings_as_params() {
        let msg = "pain must be in 0.0..=10.0";
        let body = serde_json::json!({ "error": msg }).to_string();
        assert_eq!(
            map(400, body.as_bytes()),
            MemoryStoreError::InvalidParams(msg.to_string())
        );
    }

    /// DRM-102 test 6: the middleware's `X-Agent-Root` 400s are
    /// `InvalidRequest` (-32600) with the same text. The caller cannot fix
    /// them by changing a tool's arguments.
    #[test]
    fn status_400_agent_root_strings_are_invalid_request() {
        for msg in [
            "X-Agent-Root header missing: send the absolute path of the folder that holds .agent/",
            "X-Agent-Root is not UTF-8: send the absolute path of the folder that holds .agent/",
            "X-Agent-Root must be the absolute path of the folder that holds .agent/; got \".\"",
        ] {
            let body = serde_json::json!({ "error": msg }).to_string();
            assert_eq!(
                map(400, body.as_bytes()),
                MemoryStoreError::InvalidRequest(msg.to_string()),
                "{msg}"
            );
        }
    }

    /// DRM-103 test 6: a 500 that says the project's config did not load is
    /// `InvalidRequest` (-32600) with the daemon's text; any other 500 stays
    /// `Internal`.
    #[test]
    fn status_500_config_load_failed_is_invalid_request() {
        assert_eq!(
            map(500, br#"{"error":"config load failed: x"}"#),
            MemoryStoreError::InvalidRequest("config load failed: x".to_string())
        );
        assert!(
            matches!(
                map(500, br#"{"error":"index open failed"}"#),
                MemoryStoreError::Internal(_)
            ),
            "any other 500 stays Internal"
        );
    }

    /// Test 3: any other 400 body gets the generic label, which never names
    /// the header.
    #[test]
    fn status_400_other_bodies_get_the_generic_label() {
        let bodies: [&[u8]; 8] = [
            b"",
            b"not json",
            br#"{"error":5}"#,
            br#"{"error":""}"#,
            br#"{"error":"   "}"#,
            br#"["error"]"#,
            br#"{"message":"x"}"#,
            b"Failed to parse the request body as JSON: expected value at line 1 column 1",
        ];
        for body in bodies {
            let err = map(400, body);
            assert_eq!(
                err,
                MemoryStoreError::InvalidParams(
                    "daemon rejected the request (HTTP 400)".to_string()
                ),
                "body {:?}",
                String::from_utf8_lossy(body)
            );
            assert!(!err.to_string().contains("X-Agent-Root"));
        }
    }

    /// Test 4: a 404 is the store's not-registered message, whatever the
    /// body; the raw body is dropped (DRM-107 changed the message).
    #[test]
    fn status_404_is_the_not_registered_message() {
        for body in [br#"{"error":"agent root not registered"}"#.as_slice(), b""] {
            assert_eq!(
                map(404, body),
                MemoryStoreError::InvalidRequest(
                    "the store in /r/proj is not registered with the running daemon. Run \
                     `dreamd init` in /r/proj once: it registers the existing store without \
                     changing its files (a clone or a worktree is not registered until \
                     then), and the next call works without a restart."
                        .to_string()
                )
            );
        }
    }

    /// DRM-107 test 1: a `DaemonStore` for `/r/proj` answers a 404 with its
    /// own root and the `init` command its launcher runs.
    #[cfg(unix)]
    #[test]
    fn status_404_names_the_root_and_the_init_command() {
        use crate::launcher::Launcher;
        for (launcher, init) in [
            (Launcher::Binary, "dreamd init"),
            (Launcher::Npx, "npx -y dreamd-mcp init"),
        ] {
            let store = DaemonStore::uds(
                PathBuf::from("/nonexistent/dreamd.sock"),
                "/r/proj".to_string(),
                launcher,
            );
            let want = format!(
                "the store in /r/proj is not registered with the running daemon. Run `{init}` \
                 in /r/proj once: it registers the existing store without changing its files \
                 (a clone or a worktree is not registered until then), and the next call \
                 works without a restart."
            );
            assert_eq!(
                map_remote_status_error(
                    status(404),
                    &Bytes::from_static(br#"{"error":"agent root not registered"}"#),
                    &store.not_registered,
                ),
                MemoryStoreError::InvalidRequest(want),
                "{launcher:?}"
            );
        }
    }

    /// Test 5: a 413, from the coordinator or from axum's body limit, is one
    /// fixed message. The only test that spells the line cap.
    #[test]
    fn status_413_is_the_learning_too_large_message() {
        for body in [
            br#"{"error":"payload too large"}"#.as_slice(),
            b"Failed to buffer the request body: length limit exceeded",
        ] {
            assert_eq!(
                map(413, body),
                MemoryStoreError::InvalidParams(learning_too_large_message())
            );
        }
        assert_eq!(
            learning_too_large_message(),
            "learning exceeds 4096 bytes as a JSONL line; shorten content"
        );
    }

    /// Test 6: a 414, with hyper's empty body or the daemon's JSON, is the
    /// shared query message.
    #[test]
    fn status_414_is_the_query_too_long_message() {
        let daemon_body = serde_json::json!({ "error": query_too_long_message() }).to_string();
        for body in [b"".as_slice(), daemon_body.as_bytes()] {
            assert_eq!(
                map(414, body),
                MemoryStoreError::InvalidParams(query_too_long_message())
            );
        }
    }

    /// Test 7: the arms this ticket does not change.
    #[test]
    fn unchanged_arms_keep_their_kind() {
        assert_eq!(
            map(415, b""),
            MemoryStoreError::InvalidRequest("content-type rejected (defensive)".to_string())
        );
        for code in [401, 403, 422, 500, 503] {
            assert!(
                matches!(map(code, b"x"), MemoryStoreError::Internal(_)),
                "{code} must stay Internal"
            );
        }
        assert_eq!(
            map(500, br#"{"error":"recall failed: x"}"#),
            MemoryStoreError::Internal(
                r#"daemon error 500 Internal Server Error: {"error":"recall failed: x"}"#
                    .to_string()
            )
        );
    }

    /// BZR-1519: a version mismatch reaches the MCP caller as the sentence
    /// alone. The other transport stages keep their stage prefix.
    #[test]
    fn map_transport_error_passes_a_version_mismatch_through() {
        use crate::daemon_client::{version_mismatch_message, DaemonTransportError};
        use crate::launcher::Launcher;

        let sentence = version_mismatch_message("1.3.0", "1.2.2", Launcher::Binary);
        assert_eq!(
            map_transport_error(DaemonTransportError::VersionMismatch(sentence.clone())),
            MemoryStoreError::Internal(sentence)
        );
        assert_eq!(
            map_transport_error(DaemonTransportError::Handshake("eof".to_string())),
            MemoryStoreError::Internal(r#"daemon handshake failed: Handshake("eof")"#.to_string())
        );
    }

    /// DRM-121 test 6: a timed-out append says it may have been written and
    /// how to retry it; a timed-out recall does not. The fake answers the
    /// version probe (DRM-122) and nothing else.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_append_says_it_may_have_been_written() {
        use crate::launcher::Launcher;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("silent.sock");
        let fake = FakeDaemon::start(&sock, |line| {
            line.starts_with("GET /api/v1/health ")
                .then(|| fake_response("400 Bad Request", Some(THIS_VERSION), "{}"))
        });
        let store = DaemonStore::uds(sock.clone(), "/r/proj".to_string(), Launcher::Binary)
            .with_deadline(std::time::Duration::from_millis(200));

        // Bounded, so a call with no deadline fails here instead of hanging.
        let bound = std::time::Duration::from_secs(5);
        let appended = tokio::time::timeout(
            bound,
            store.append(learn("rust::deadline", Some(5.0), Some(5.0))),
        )
        .await
        .expect("the append ran 5 s past its deadline");
        match appended {
            Err(MemoryStoreError::Internal(msg)) => {
                assert!(msg.contains("may have been written"), "{msg}");
                assert!(msg.contains("client_dedup_key"), "{msg}");
                assert!(msg.contains(&sock.display().to_string()), "{msg}");
            }
            other => panic!("expected Internal, got {other:?}"),
        }
        let recalled = tokio::time::timeout(bound, store.recall_json("deadline", 5))
            .await
            .expect("the recall ran 5 s past its deadline");
        match recalled {
            Err(MemoryStoreError::Internal(msg)) => {
                assert!(msg.contains("did not answer within 200 ms"), "{msg}");
                assert!(!msg.contains("may have been written"), "{msg}");
            }
            other => panic!("expected Internal, got {other:?}"),
        }
        assert_eq!(fake.count("GET /api/v1/health"), 1, "one probe passed");
    }

    /// This binary's version, as the fakes below answer it.
    #[cfg(unix)]
    const THIS_VERSION: &str = env!("CARGO_PKG_VERSION");

    /// One raw HTTP/1.1 response.
    #[cfg(unix)]
    fn fake_response(status: &str, version: Option<&str>, body: &str) -> Vec<u8> {
        let version = version
            .map(|v| format!("x-dreamd-version: {v}\r\n"))
            .unwrap_or_default();
        format!(
            "HTTP/1.1 {status}\r\n{version}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// A UDS fake daemon: each connection on its own thread. It records every
    /// request line, then writes what `answer` gives for it, or holds the
    /// connection open without answering when `answer` gives `None`.
    #[cfg(unix)]
    struct FakeDaemon {
        seen: Arc<Mutex<Vec<String>>>,
    }

    #[cfg(unix)]
    impl FakeDaemon {
        fn start(
            sock: &Path,
            answer: impl Fn(&str) -> Option<Vec<u8>> + Send + Sync + 'static,
        ) -> Self {
            use std::io::{BufRead, Write};

            let listener = std::os::unix::net::UnixListener::bind(sock).expect("bind");
            let seen = Arc::new(Mutex::new(Vec::new()));
            let answer = Arc::new(answer);
            let log = Arc::clone(&seen);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let log = Arc::clone(&log);
                    let answer = Arc::clone(&answer);
                    std::thread::spawn(move || {
                        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                        let mut request_line = String::new();
                        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut length = 0usize;
                        let mut line = String::new();
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            if line == "\r\n" {
                                break;
                            }
                            if let Some(v) =
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                length = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; length];
                        let _ = std::io::Read::read_exact(&mut reader, &mut body);
                        let request_line = request_line.trim_end().to_string();
                        log.lock().unwrap().push(request_line.clone());
                        match answer(&request_line) {
                            Some(bytes) => {
                                let _ = stream.write_all(&bytes);
                            }
                            // Hold the connection without answering.
                            None => std::thread::sleep(std::time::Duration::from_secs(30)),
                        }
                    });
                }
            });
            Self { seen }
        }

        /// How many requests began with `prefix` (method and path).
        fn count(&self, prefix: &str) -> usize {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|line| line.starts_with(prefix))
                .count()
        }
    }

    /// A learn body the store parses.
    #[cfg(unix)]
    const LEARN_BODY: &str = r#"{"id":"evt_01ARZ3NDEKTSV4RRFFQ69G5FAV","timestamp":"2026-11-20T00:00:00+00:00","deduplicated":false}"#;

    /// DRM-122 test 2: a daemon that sends no version is refused at the
    /// probe, before any learn reaches it.
    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_store_checks_the_version_before_the_first_write() {
        use crate::launcher::Launcher;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("old.sock");
        let fake = FakeDaemon::start(&sock, |_| {
            Some(fake_response("201 Created", None, LEARN_BODY))
        });
        let store = DaemonStore::uds(sock, "/r/proj".to_string(), Launcher::Binary);
        match store.append(learn("rust::preflight", None, None)).await {
            Err(MemoryStoreError::Internal(msg)) => {
                assert!(msg.contains("daemon unknown"), "{msg}")
            }
            other => panic!("expected Internal, got {other:?}"),
        }
        assert_eq!(fake.count("GET /api/v1/health"), 1);
        assert_eq!(fake.count("POST /api/v1/learn"), 0, "nothing was written");
    }

    /// DRM-122 test 3: a probe that passes is kept: two appends and a recall
    /// cost one probe.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_passing_probe_runs_once() {
        use crate::launcher::Launcher;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("current.sock");
        let fake = FakeDaemon::start(&sock, |line| {
            Some(if line.starts_with("POST /api/v1/learn ") {
                fake_response("201 Created", Some(THIS_VERSION), LEARN_BODY)
            } else if line.starts_with("GET /api/v1/recall") {
                fake_response("200 OK", Some(THIS_VERSION), r#"{"results":[]}"#)
            } else {
                fake_response("400 Bad Request", Some(THIS_VERSION), "{}")
            })
        });
        let store = DaemonStore::uds(sock, "/r/proj".to_string(), Launcher::Binary);
        store
            .append(learn("rust::preflight", None, None))
            .await
            .expect("first append");
        store
            .append(learn("rust::preflight", None, None))
            .await
            .expect("second append");
        store.recall_json("preflight", 5).await.expect("recall");
        assert_eq!(fake.count("GET /api/v1/health"), 1, "one probe");
        assert_eq!(fake.count("POST /api/v1/learn"), 2);
        assert_eq!(fake.count("GET /api/v1/recall"), 1);
    }

    /// DMD-131: a store with no token goes without one. When the daemon
    /// refuses it and mints the token, the client reads it and sends once
    /// more; a refusal with the same token is not sent again.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_token_is_read_again_and_sent_once_more() {
        use crate::launcher::Launcher;

        let dir = tempfile::tempdir().expect("tempdir");
        let project = dir.path().join("proj");
        std::fs::create_dir_all(project.join(".agent")).unwrap();
        let sock = dir.path().join("token.sock");
        let minted_in = project.clone();
        let fake = FakeDaemon::start(&sock, move |line| {
            Some(if line.starts_with("POST /api/v1/learn ") {
                match crate::project_token::read(&minted_in).unwrap() {
                    // The first learn: mint, as the daemon does, and refuse.
                    None => {
                        crate::project_token::load_or_mint(&minted_in).unwrap();
                        let body = serde_json::json!({
                            "error": crate::project_token::refused_message(&minted_in)
                        })
                        .to_string();
                        fake_response("403 Forbidden", Some(THIS_VERSION), &body)
                    }
                    Some(_) => fake_response("201 Created", Some(THIS_VERSION), LEARN_BODY),
                }
            } else if line.starts_with("GET /api/v1/recall") {
                let body = serde_json::json!({
                    "error": crate::project_token::refused_message(&minted_in)
                })
                .to_string();
                fake_response("403 Forbidden", Some(THIS_VERSION), &body)
            } else {
                fake_response("400 Bad Request", Some(THIS_VERSION), "{}")
            })
        });
        let store = DaemonStore::uds(
            sock,
            project.to_string_lossy().into_owned(),
            Launcher::Binary,
        );
        store
            .append(learn("rust::token", None, None))
            .await
            .expect("the second send goes through");
        assert_eq!(
            fake.count("POST /api/v1/learn"),
            2,
            "refused once, sent once more"
        );
        assert!(!project.join(".agent/.dreamd/project_token.tmp").exists());

        match store.recall_json("token", 5).await {
            Err(MemoryStoreError::InvalidRequest(msg)) => {
                assert!(
                    msg.starts_with(crate::project_token::PROJECT_TOKEN_REFUSED_PREFIX),
                    "{msg}"
                )
            }
            other => panic!("expected InvalidRequest, got {other:?}"),
        }
        assert_eq!(
            fake.count("GET /api/v1/recall"),
            1,
            "same token: not sent again"
        );
    }

    /// DRM-122 test 4: a failed probe is not kept. The first append fails and
    /// sends nothing; the second probes again and goes through.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_probe_is_tried_again() {
        use crate::launcher::Launcher;
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("fixed.sock");
        let probes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&probes);
        let fake = FakeDaemon::start(&sock, move |line| {
            Some(if line.starts_with("GET /api/v1/health ") {
                let version = (counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0)
                    .then_some(THIS_VERSION);
                fake_response("400 Bad Request", version, "{}")
            } else {
                fake_response("201 Created", Some(THIS_VERSION), LEARN_BODY)
            })
        });
        let store = DaemonStore::uds(sock, "/r/proj".to_string(), Launcher::Binary);
        match store.append(learn("rust::preflight", None, None)).await {
            Err(MemoryStoreError::Internal(msg)) => {
                assert!(msg.contains("daemon unknown"), "{msg}")
            }
            other => panic!("expected the first append to fail, got {other:?}"),
        }
        assert_eq!(
            fake.count("POST /api/v1/learn"),
            0,
            "the first append sent nothing"
        );
        store
            .append(learn("rust::preflight", None, None))
            .await
            .expect("the second append, after a passing probe");
        assert_eq!(fake.count("GET /api/v1/health"), 2, "probed again");
        assert_eq!(fake.count("POST /api/v1/learn"), 1);
    }

    /// DRM-161 test 4: a daemon-mode store whose root ends in a space sends
    /// nothing, not even the version probe. Recall and append are both
    /// `InvalidRequest`, though the fake would answer either.
    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_store_sends_nothing_for_a_root_ending_in_a_space_drm161() {
        use crate::launcher::Launcher;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("spaced.sock");
        let fake = FakeDaemon::start(&sock, |line| {
            Some(if line.starts_with("GET /api/v1/health ") {
                fake_response("400 Bad Request", Some(THIS_VERSION), "{}")
            } else {
                fake_response("200 OK", Some(THIS_VERSION), r#"{"results":[]}"#)
            })
        });
        let store = DaemonStore::uds(sock, "/r/proj ".to_string(), Launcher::Binary)
            .with_deadline(std::time::Duration::from_millis(200));

        // Bounded, so a call with no deadline fails here instead of hanging.
        let bound = std::time::Duration::from_secs(5);
        let recalled = tokio::time::timeout(bound, store.recall_json("spaced", 5))
            .await
            .expect("the recall ran 5 s past its deadline");
        match recalled {
            Err(MemoryStoreError::InvalidRequest(m)) => {
                assert!(m.contains("\"/r/proj \""), "{m}");
                assert!(m.contains("ends in a space or tab"), "{m}");
            }
            other => panic!("recall: expected InvalidRequest, got {other:?}"),
        }
        let appended = tokio::time::timeout(
            bound,
            store.append(learn("rust::spaced", Some(5.0), Some(5.0))),
        )
        .await
        .expect("the append ran 5 s past its deadline");
        match appended {
            Err(MemoryStoreError::InvalidRequest(m)) => {
                assert!(m.contains("\"/r/proj \""), "{m}");
                assert!(m.contains("ends in a space or tab"), "{m}");
            }
            other => panic!("append: expected InvalidRequest, got {other:?}"),
        }
        let seen = fake.seen.lock().unwrap().clone();
        assert!(seen.is_empty(), "no probe and no call: {seen:?}");
    }

    /// Test 8: a query at the limit builds, and its URI fits the `http`
    /// crate's 65,534 bytes even when every byte is percent-encoded.
    #[test]
    fn build_recall_request_at_the_limit() {
        let ascii = "a".repeat(MAX_RECALL_QUERY_BYTES);
        let encoded = "é".repeat(MAX_RECALL_QUERY_BYTES / 2);
        assert_eq!(encoded.len(), MAX_RECALL_QUERY_BYTES);
        for query in [ascii, encoded] {
            let req = build_recall_request(&query, MAX_RECALL_K, "/home/u/project")
                .expect("a query at the limit builds");
            assert!(req.uri().to_string().len() <= 65_534);
        }
    }

    /// Test 9: a query over the limit is refused before anything is built,
    /// and never with the `http` crate's "uri too long".
    #[test]
    fn build_recall_request_over_the_limit() {
        let over_chars = "é".repeat(MAX_RECALL_QUERY_BYTES / 2 + 1);
        assert_eq!(over_chars.len(), MAX_RECALL_QUERY_BYTES + 2);
        for query in [
            "a".repeat(MAX_RECALL_QUERY_BYTES + 1),
            over_chars,
            "word ".repeat(20_480),
        ] {
            let err = build_recall_request(&query, 5, "/home/u/project")
                .expect_err("a query over the limit is refused");
            assert_eq!(
                err,
                MemoryStoreError::InvalidParams(query_too_long_message())
            );
            assert!(!err.to_string().to_lowercase().contains("uri too long"));
        }

        // A builder failure that is not the caller's input stays Internal.
        match build_recall_request("q", 5, "/tmp/a\nb") {
            Err(MemoryStoreError::Internal(m)) => {
                assert!(m.starts_with("build recall request failed: "), "{m}")
            }
            other => panic!("expected Internal, got {other:?}"),
        }
    }

    /// DRM-109 test 4: in-process `search_nodes` refuses a `k` over the
    /// limit with the daemon's message, though the store could search.
    #[cfg(unix)]
    #[tokio::test]
    async fn in_process_search_refuses_k_over_100() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join(".agent")).expect(".agent");
        let store = InProcessStore::new(
            Some(AgentRoot::new(dir.path())),
            None,
            None,
            new_index_map(),
        );
        assert_eq!(
            store.recall_json("tokio", 101).await.unwrap_err(),
            MemoryStoreError::InvalidParams("k must be at most 100".to_string())
        );
    }

    /// DRM-109 test 5: the daemon client refuses a `k` over the limit before
    /// it builds a request, with the daemon's message.
    #[test]
    fn build_recall_request_refuses_k_over_100() {
        assert_eq!(
            build_recall_request("tokio", 101, "/home/u/project").unwrap_err(),
            MemoryStoreError::InvalidParams("k must be at most 100".to_string())
        );
        let req = build_recall_request("tokio", MAX_RECALL_K, "/home/u/project")
            .expect("k at the limit builds");
        assert_eq!(req.uri().to_string(), "/api/v1/recall?q=tokio&k=100");
    }

    /// DMD-254: the daemon client names the registered caller with
    /// `client=`, encoded; with none the request is unchanged.
    #[test]
    fn build_recall_request_as_adds_the_caller() {
        let req = build_recall_request_as("tokio", 5, Some("claude code"), "/home/u/project")
            .expect("builds");
        assert_eq!(
            req.uri().to_string(),
            "/api/v1/recall?q=tokio&k=5&client=claude%20code"
        );
        for none in [None, Some(""), Some("  ")] {
            let req = build_recall_request_as("tokio", 5, none, "/home/u/project").unwrap();
            assert_eq!(req.uri().to_string(), "/api/v1/recall?q=tokio&k=5");
        }
        let parsed =
            crate::ingress::wire::RecallParams::from_query("q=tokio&k=5&client=claude%20code")
                .unwrap();
        assert_eq!(parsed.client.as_deref(), Some("claude code"));
    }

    /// DMD-130: the daemon client sends `min_trust=` after `client=`; with
    /// no minimum the request is unchanged.
    #[test]
    fn build_recall_request_min_adds_the_minimum() {
        let req = build_recall_request_min(
            "tokio",
            5,
            Some("cursor"),
            Some(crate::labels::Label::LocalUnverified),
            "/home/u/project",
        )
        .expect("builds");
        assert_eq!(
            req.uri().to_string(),
            "/api/v1/recall?q=tokio&k=5&client=cursor&min_trust=local_unverified"
        );
        let req = build_recall_request_min("tokio", 5, None, None, "/home/u/project").unwrap();
        assert_eq!(req.uri().to_string(), "/api/v1/recall?q=tokio&k=5");
        let parsed =
            crate::ingress::wire::RecallParams::from_query("q=tokio&min_trust=legacy").unwrap();
        assert_eq!(parsed.min_trust.as_deref(), Some("legacy"));
    }

    /// DMD-10: the daemon client sends `mode=exact` last; in the default mode
    /// the request is the one it always was.
    #[test]
    fn build_recall_request_mode_adds_exact_only() {
        let req = build_recall_request_mode(
            "tokio",
            5,
            Some("cursor"),
            Some(crate::labels::Label::LocalUnverified),
            crate::RecallMode::Exact,
            "/home/u/project",
        )
        .unwrap();
        assert_eq!(
            req.uri().to_string(),
            "/api/v1/recall?q=tokio&k=5&client=cursor&min_trust=local_unverified&mode=exact"
        );
        let req = build_recall_request_mode(
            "tokio",
            5,
            None,
            None,
            crate::RecallMode::Default,
            "/home/u/project",
        )
        .unwrap();
        assert_eq!(req.uri().to_string(), "/api/v1/recall?q=tokio&k=5");
        let parsed = crate::ingress::wire::RecallParams::from_query("q=tokio&mode=exact").unwrap();
        assert_eq!(parsed.mode.as_deref(), Some("exact"));
    }

    /// The `X-Agent-Root` a built request carries, as a string.
    fn sent_root(req: &hyper::Request<Full<Bytes>>) -> Option<&str> {
        req.headers()
            .get("x-agent-root")
            .and_then(|v| v.to_str().ok())
    }

    /// DRM-161 test 2: the recall builder refuses a root that ends in a
    /// space or a tab, as `InvalidRequest` naming it, before it checks `k`.
    /// A space inside the root builds and travels as it is.
    #[test]
    fn build_recall_request_refuses_a_root_ending_in_a_space_or_tab_drm161() {
        for root in ["/p/x ", "/p/x\t"] {
            for k in [5, MAX_RECALL_K + 1] {
                match build_recall_request("tokio", k, root) {
                    Err(MemoryStoreError::InvalidRequest(m)) => {
                        assert!(m.contains(&format!("{root:?}")), "{root:?}, k {k}: {m}");
                        assert!(m.contains("ends in a space or tab"), "{root:?}, k {k}: {m}");
                    }
                    other => panic!("{root:?}, k {k}: expected InvalidRequest, got {other:?}"),
                }
            }
        }
        let req = build_recall_request("tokio", 5, "/p/a b/x").expect("an inner space builds");
        assert_eq!(sent_root(&req), Some("/p/a b/x"));
    }

    /// DRM-161 test 3: the learn builder refuses the same roots the same way.
    #[test]
    fn build_learn_request_refuses_a_root_ending_in_a_space_or_tab_drm161() {
        for root in ["/p/x ", "/p/x\t"] {
            match build_learn_request(&learn("rust::x", None, None), root) {
                Err(MemoryStoreError::InvalidRequest(m)) => {
                    assert!(m.contains(&format!("{root:?}")), "{root:?}: {m}");
                    assert!(m.contains("ends in a space or tab"), "{root:?}: {m}");
                }
                other => panic!("{root:?}: expected InvalidRequest, got {other:?}"),
            }
        }
        let req = build_learn_request(&learn("rust::x", None, None), "/p/a b/x")
            .expect("an inner space builds");
        assert_eq!(sent_root(&req), Some("/p/a b/x"));
    }

    fn learn(skill_action: &str, pain: Option<f64>, importance: Option<f64>) -> AppendRequest {
        AppendRequest {
            x_source: None,
            content: "c".to_string(),
            source_harness: "test".to_string(),
            skill_action: skill_action.to_string(),
            pain,
            importance,
            client_dedup_key: None,
            pinned: false,
            trust_cap: None,
            content_origin: None,
            client_auth: None,
        }
    }

    /// The JSON body of a built learn request.
    async fn sent_body(req: hyper::Request<Full<Bytes>>) -> serde_json::Value {
        use http_body_util::BodyExt;

        let body = req.into_body().collect().await.expect("body").to_bytes();
        serde_json::from_slice(&body).expect("json body")
    }

    /// DRM-106 test 6: the dedup key travels in the body, so a key a header
    /// cannot carry (`a\nb`) builds, and no `x-client-dedup-key` is sent.
    #[tokio::test]
    async fn build_learn_request_sends_the_key_in_the_body() {
        let mut append = learn("rust::x", None, None);
        append.client_dedup_key = Some("a\nb".to_string());
        let req = build_learn_request(&append, "/r")
            .unwrap_or_else(|e| panic!("key a\\nb: the request builds; got {e:?}"));
        assert!(
            req.headers().get("x-client-dedup-key").is_none(),
            "the key is not sent as a header"
        );
        let sent = sent_body(req).await;
        assert_eq!(sent["client_dedup_key"], "a\nb", "{sent}");
    }

    /// DMD-11: the source pointer travels as given, for the daemon's ingress
    /// to check, and an append without one sends no `x_source` key (the
    /// body, and so a client MAC over it, is what it was).
    #[tokio::test]
    async fn build_learn_request_sends_the_pointer_as_given() {
        let mut append = learn("rust::x", None, None);
        let sent = sent_body(build_learn_request(&append, "/r").expect("builds")).await;
        assert!(sent.get("x_source").is_none(), "{sent}");
        let bad = serde_json::json!({"kind": "code", "commit": "abc"});
        append.x_source = Some(bad.clone());
        let sent = sent_body(build_learn_request(&append, "/r").expect("builds")).await;
        assert_eq!(sent["x_source"], bad, "{sent}");
    }

    /// DRM-104 test 2 (was test 10): the client checks nothing the daemon
    /// checks. A bad score and a bad `skill_action` are sent as given, for
    /// the daemon's one ingress call to answer; an omitted score is `5.0`.
    #[tokio::test]
    async fn build_learn_request_sends_the_raw_fields() {
        for pain in [12.0, -0.5, 10.000_000_1] {
            let req = build_learn_request(&learn("Rust.Tokio", Some(pain), Some(pain)), "/r")
                .unwrap_or_else(|e| panic!("pain {pain}: the request builds; got {e:?}"));
            let sent = sent_body(req).await;
            assert_eq!(sent["pain"].as_f64(), Some(pain), "pain {pain}: {sent}");
            assert_eq!(
                sent["importance"].as_f64(),
                Some(pain),
                "importance {pain}: {sent}"
            );
            assert_eq!(sent["skill_action"], "Rust.Tokio", "{sent}");
        }

        let req = build_learn_request(&learn("rust::x", None, None), "/r").expect("builds");
        let sent = sent_body(req).await;
        assert_eq!(sent["pain"].as_f64(), Some(5.0), "{sent}");
        assert_eq!(sent["importance"].as_f64(), Some(5.0), "{sent}");
    }

    /// DRM-104 test 3 (Amendment 4): a score JSON cannot carry is sent as
    /// `f64::MAX`, which the daemon's ingress refuses in its own order. The
    /// client refuses nothing.
    #[tokio::test]
    async fn build_learn_request_sends_a_score_json_cannot_carry_as_out_of_range() {
        for bad in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
            let req = build_learn_request(&learn("rust::x", Some(bad), None), "/r")
                .unwrap_or_else(|e| panic!("pain {bad}: the request builds; got {e:?}"));
            let sent = sent_body(req).await;
            assert_eq!(sent["pain"].as_f64(), Some(f64::MAX), "pain {bad}: {sent}");
            assert_eq!(sent["importance"].as_f64(), Some(5.0), "omitted: {sent}");

            let req = build_learn_request(&learn("rust::x", None, Some(bad)), "/r")
                .unwrap_or_else(|e| panic!("importance {bad}: the request builds; got {e:?}"));
            let sent = sent_body(req).await;
            assert_eq!(
                sent["importance"].as_f64(),
                Some(f64::MAX),
                "importance {bad}: {sent}"
            );
            assert_eq!(sent["pain"].as_f64(), Some(5.0), "omitted: {sent}");
        }
    }

    /// DRM-104 test 3b (Amendment 4): a call with a non-finite score answers in
    /// daemon mode as it does in process. The daemon-mode answer is the
    /// client's refusal if it makes one, else the daemon's ingress over the
    /// body the client sends.
    #[tokio::test]
    async fn non_finite_scores_answer_like_in_process() {
        let nan = f64::NAN;
        let inf = f64::INFINITY;
        for (skill_action, pain, importance) in [
            ("Rust.Tokio", Some(nan), Some(5.0)),
            ("rust::x", Some(12.0), Some(nan)),
            ("rust::x", Some(nan), None),
            ("rust::x", None, Some(f64::NEG_INFINITY)),
            ("Rust.Tokio", Some(inf), Some(inf)),
        ] {
            let row = format!("({skill_action:?}, {pain:?}, {importance:?})");
            let req = learn(skill_action, pain, importance);
            let in_process = LearnIngress::build_agent_learning(
                &req.content,
                &req.source_harness,
                &req.skill_action,
                req.pain,
                req.importance,
                false,
            )
            .expect_err("in process refuses the row")
            .to_string();

            let daemon_mode = match build_learn_request(&req, "/r") {
                Err(
                    MemoryStoreError::InvalidParams(m)
                    | MemoryStoreError::InvalidRequest(m)
                    | MemoryStoreError::Internal(m),
                ) => m,
                Ok(http) => {
                    let sent = sent_body(http).await;
                    match (sent["pain"].as_f64(), sent["importance"].as_f64()) {
                        (Some(p), Some(i)) => LearnIngress::build_agent_learning(
                            sent["content"].as_str().expect("content"),
                            sent["source_harness"].as_str().expect("source_harness"),
                            sent["skill_action"].as_str().expect("skill_action"),
                            Some(p),
                            Some(i),
                            false,
                        )
                        .expect_err("the daemon refuses the row")
                        .to_string(),
                        // Not a JSON number: the daemon's extractor refuses the
                        // body before ingress runs.
                        _ => format!("the daemon cannot read the body: {sent}"),
                    }
                }
            };
            assert_eq!(daemon_mode, in_process, "{row}");
        }
    }
}

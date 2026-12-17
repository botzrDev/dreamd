//! MCP server for dreamd (WEG-77).
//!
//! Exposes exactly two tools — `search_nodes` and `append_node` — whose names
//! are intentionally identical to the Anthropic reference memory server so that
//! MCP harnesses (Claude Code, Cursor, OpenCode) can treat dreamd as a drop-in
//! memory provider.
//!
//! Start-up logic on **Unix**:
//!   1. If the dreamd daemon socket is reachable, serve the same MCP tool
//!      surface over stdio but back each tool call with an HTTP-over-UDS client
//!      to the daemon (`DaemonStore::uds`) so memory is shared across every
//!      harness pointed at the same daemon.
//!   2. If the daemon is not running, fall back to an in-process MCP server
//!      that answers tool calls directly ([`InProcessStore`]).
//!
//! Before either, a folder with no project store gets
//! [`NotSetUpStore`]: both tools answer
//! that the folder is not set up, and no daemon is called (DRM-101).
//!
//! Both paths expose identical tools: `search_nodes` performs recall (WEG-78)
//! and `append_node` writes the learning durably (WEG-79).
//!
//! **Off Unix** (AILAB-192) there is step 1 and nothing else: if the daemon
//! published a live loopback address to `~/.agent/server.json` and
//! `~/.agent/auth.json` holds a readable bearer token, tool calls are proxied
//! over loopback TCP with the bearer token (`DaemonStore::tcp`); otherwise
//! `run_mcp_server` returns
//! [`McpRunError::Unsupported`]. There is no in-process fallback: tool calls
//! go to `dreamd watch`, which holds the project writer lock and the index.
//!
//! **Transport** (AILAB-206): stdio by default. `dreamd mcp --bind <ADDR>`
//! serves the same server, chosen by the same steps above, over Streamable HTTP
//! at `/mcp` instead (see `docs/mcp-transports.md`). That transport is compiled
//! only with the non-default `mcp-http` cargo feature (it adds ~1.5 MB to the
//! stripped binary, which CI's size gate, `MAX_BYTES` in
//! `.github/workflows/ci.yml`, holds under 24 MiB); without it `--bind` is
//! [`McpRunError::HttpTransportNotBuilt`] before anything binds. With it, the
//! listener is bound first, through the non-loopback gate (AILAB-197)
//! [`server::bind_listen`](crate::server::bind_listen), so a refused address fails
//! before any backend is chosen. `--bind` is not a way around "proxy or
//! refuse": off Unix it still needs a live daemon.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::coordinator::MemoryCoordinatorMsg;
use crate::ingress::DEFAULT_RECALL_K;
#[cfg(unix)]
use crate::memory_store::{new_index_map, NotSetUpStore, PinnedIndex, SharedIndexMap};
use crate::memory_store::{
    AppendRequest, DaemonStore, InProcessStore, MemoryStoreError, SharedMemoryStore,
};
// These three are used only by the Unix `run_mcp_server`, whose in-process
// arm prints the disclosure and opens a `ProjectRuntime`; off Unix they would
// be unused imports (AILAB-174).
#[cfg(unix)]
use crate::privacy::DR413_DISCLOSURE;
#[cfg(unix)]
use crate::server::ProjectRuntime;
#[cfg(unix)]
use crate::server::Supervisor;
#[cfg(unix)]
use crate::writer_lock::WriterKind;
// AILAB-206: `dreamd mcp --bind` options, and the gate they bind through.
// Target-free — `server::watch` compiles on every target — but the gate itself
// is only reachable when the `mcp-http` transport is compiled in.
use crate::server::WatchListen;
#[cfg(feature = "mcp-http")]
use crate::server::{bind_listen, WatchError};
use crate::AgentRoot;

#[cfg(unix)]
use crate::server::tantivy_handle::TantivyIndexHandle;

// Loopback-TCP daemon store (AILAB-192). Both types are cfg-free in
// `daemon_client`; the import is gated because only `with_remote_tcp` names
// them and an unused import is a `-D warnings` failure on Unix.
#[cfg(not(unix))]
use crate::daemon_client::{AuthToken, DaemonEndpoint};

#[cfg(feature = "mcp-http")]
pub(crate) mod http;

// Error type

/// Errors surfaced by [`run_mcp_server`].
#[derive(Debug, thiserror::Error)]
pub enum McpRunError {
    /// Underlying OS / file I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The MCP service itself returned an error string.
    #[error("MCP service error: {0}")]
    Service(String),
    /// Home directory could not be resolved.
    #[error("could not determine home directory")]
    NoHome,
    /// `DREAMD_SOCK` was set to a relative path.
    #[error("DREAMD_SOCK is not an absolute path: {0}")]
    InvalidSockPath(PathBuf),
    /// Non-Unix host with no daemon to proxy to (AILAB-174, AILAB-192). Off
    /// Unix `dreamd mcp` is proxy-or-refuse: with a live loopback daemon it
    /// serves a `DaemonStore::tcp`, and without one it returns this rather
    /// than booting an in-process store. `dreamd watch` is the writer.
    /// Declared unconditionally so this copy is testable on Linux.
    #[error(
        "start `dreamd watch` before `dreamd mcp`; there is no in-process server on Windows (see docs/windows.md)"
    )]
    Unsupported,
    /// `dreamd mcp --bind` was refused by
    /// [`server::bind_listen`](crate::server::bind_listen) (AILAB-206): a non-loopback
    /// address without `--insecure`, or a listener that came up non-loopback.
    /// The payload is the gate's own sentence, which names `--insecure`, and is
    /// the whole `Display`. A start failure, exit 1.
    #[error("{0}")]
    Bind(String),
    /// `dreamd mcp --bind` on a build without the `mcp-http` cargo feature
    /// (AILAB-206). Streamable HTTP is off by default so the release binary
    /// stays under CI's size gate (`MAX_BYTES` in `.github/workflows/ci.yml`);
    /// the flag still parses, and is refused here — before
    /// anything binds — rather than silently serving stdio. Declared
    /// unconditionally so the copy is testable in every build. A usage refusal,
    /// exit 2.
    #[error(
        "--bind needs the Streamable HTTP transport, which this dreamd was built without; \
         rebuild with `--features mcp-http` (see docs/mcp-transports.md)"
    )]
    HttpTransportNotBuilt,
}

#[cfg(feature = "mcp-http")]
impl McpRunError {
    /// Map a [`bind_listen`] failure. `Bind` and `Io` are the only variants it
    /// returns; anything else is carried as a service error rather than
    /// dropped.
    fn from_bind(err: WatchError) -> Self {
        match err {
            WatchError::Bind(msg) => McpRunError::Bind(msg),
            WatchError::Io(io) => McpRunError::Io(io),
            other => McpRunError::Service(other.to_string()),
        }
    }
}

// Tool parameter structs

/// The `search_nodes` description, in three parts: a one-line summary, the
/// trigger phrases, and the event-vs-lesson distinction (AILAB-191).
///
/// rmcp 1.7 parses `#[tool(description = ...)]` as a darling `Option<String>`
/// (`rmcp-macros-1.7.0/src/tool.rs:85`), so the attribute demands a string
/// *literal* and cannot reference this const. The literal bytes are therefore
/// duplicated in the two `search_nodes` `#[tool]` attributes (unix and
/// `not(unix)`); `tool_attr_descriptions_match_description_consts` asserts the
/// generated `Tool.description` equals this const so the copies cannot drift.
#[allow(dead_code)] // referenced by the drift test; the attributes need literals
const SEARCH_NODES_DESCRIPTION: &str = "Search memory (events + lessons) at the start of the current task -- use when: the user's request, recall, did we discuss, what did we decide, previously decided. Hits mix raw events (source=episodic, recent/specific) and consolidated lessons (source=semantic, recurring patterns), ranked together by BM25 × salience. There is no layer argument. Each hit has an id: an evt_ id for an event, an lsn_ id for a lesson. Factor citations are on GET /api/v1/recall?explain=1 only; this tool does not take explain. Pass the user's request or a few words from it. Any text works: punctuation, code and paths are split into words, and quotes, colons, AND/OR, + and - are not operators. Every memory saved with append_node before the search is included, unless indexing it takes more than one second; then the search answers from what is already indexed. Recent memories rank higher by default; pass mode=exact to rank by text match alone, so an old exact detail is not buried, and to also search notes decay archived (those hits have archived: true) and captured tool output (obs_ ids, VERBATIM while the captured bytes are intact). Each hit has a tier: CITED when its x_source pointer resolves to the cited lines (this does not prove the note matches them), INFERRED for a lesson, REPORTED otherwise.";

/// Companion to [`SEARCH_NODES_DESCRIPTION`] for the `append_node` tool. Names
/// the real write target: `append_node` appends an episodic event to
/// `AGENT_LEARNINGS.jsonl`; `.agent/semantic/LESSONS.md` is written by the
/// dream cycle, never by this tool.
#[allow(dead_code)] // referenced by the drift test; the attributes need literals
const APPEND_NODE_DESCRIPTION: &str = "Append a raw episodic event -- use when: the user corrects you, the user states a decision, note that, remember, log this, save this lesson. Writes AGENT_LEARNINGS.jsonl, not LESSONS.md; lessons come from the dream cycle. Put the user's own words in content. One precise event beats several vague ones. Once this returns, search_nodes includes the event, unless indexing it takes more than one second.";

/// Parameters for the `search_nodes` tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchNodesParams {
    /// Free-text search query (BM25 × salience).
    pub query: String,
    // The schema's description is the doc comment, so it spells the numbers
    // (`DEFAULT_RECALL_K`, `MAX_RECALL_K`), and so does `range`, which takes
    // a literal. `search_nodes_k_schema_names_default_and_maximum` binds both
    // to the consts (DRM-109).
    /// Maximum number of results to return: a whole number from 0 to 100; default 5.
    #[schemars(range(max = 100))]
    pub k: Option<u32>,
    /// Optional minimum trust label: unknown, legacy, local_unverified, registered_client or daemon. Hits whose label ranks below it are left out, and the result's filtered object counts them. Omit it to get every hit.
    #[serde(default)]
    pub min_trust: Option<String>,
    /// Optional ranking mode: default or exact. exact ranks by text match alone, with no recency term, and also searches notes that decay archived; those hits have archived: true. Omit it for the default ranking.
    #[serde(default)]
    pub mode: Option<String>,
}

/// Parameters for the `append_node` tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AppendNodeParams {
    /// The learning content to store.
    pub content: String,
    /// The agent harness that produced this learning (e.g. "claude-code").
    pub source_harness: String,
    /// Clustering key describing the skill or action domain (e.g. "rust::async::tokio").
    /// Lowercase `[a-z0-9_]` segments joined by `::` -- no dots, hyphens, or slashes.
    pub skill_action: String,
    /// Pain score 0–10: how disruptive was this if not known?
    pub pain: Option<f64>,
    /// Importance score 0–10: how broadly applicable is this?
    pub importance: Option<f64>,
    /// Optional retry key. A second call with the same key and the same learning
    /// returns the first call's id without a second write; the same key with a
    /// different learning is stored as a new record. An empty key counts as no
    /// key. Keys are forgotten when the server restarts.
    pub client_dedup_key: Option<String>,
    /// Optional cap on this memory's trust label: unknown, legacy,
    /// local_unverified, registered_client or daemon. It can only lower the
    /// label dreamd picks from the channel it observed, never raise it.
    pub trust_cap: Option<String>,
    /// Optional: where the content came from (user, model, tool_output, web,
    /// file, unknown). Recorded beside the trust label, never ranked.
    pub content_origin: Option<String>,
    /// Optional pointer to the source this note was written from (SPEC v0.3 draft). Code: {"kind": "code", "commit": full commit id, "path": repo-relative path, "lines": "start-end", "sha256": SHA-256 of those lines' exact bytes at that commit}. Recall checks it: the hit reads tier CITED when the lines still hash the same at that commit, else REPORTED. CITED means the lines exist unchanged, not that the note's claim is true. A malformed pointer is refused.
    #[serde(default)]
    pub x_source: Option<serde_json::Value>,
}

// MCP server struct

/// MCP error for a [`MemoryStoreError`]. Kind and message are carried over
/// as they are: `InvalidParams` becomes `invalid_params` (`-32602`),
/// `InvalidRequest` becomes `invalid_request` (`-32600`), and `Internal`
/// becomes `internal_error` (`-32603`), each with the store's message
/// (BZR-1301).
impl From<MemoryStoreError> for McpError {
    fn from(e: MemoryStoreError) -> Self {
        match e {
            MemoryStoreError::InvalidParams(msg) => McpError::invalid_params(msg, None),
            MemoryStoreError::InvalidRequest(msg) => McpError::invalid_request(msg, None),
            MemoryStoreError::Internal(msg) => McpError::internal_error(msg, None),
        }
    }
}

/// MCP server exposing the `search_nodes` / `append_node` tool pair over one
/// [`MemoryStore`](crate::memory_store::MemoryStore) (BZR-173): an
/// in-process [`InProcessStore`], or a [`DaemonStore`] proxying to the daemon
/// over UDS on Unix and over loopback TCP off it. The tool methods never
/// branch on which one they hold.
#[derive(Clone)]
pub struct MemoryMcpServer {
    // Used by the #[tool_router] macro-generated dispatch code; the Rust
    // dead-code pass does not see macro-generated usage, hence the allow.
    #[allow(dead_code)]
    tool_router: rmcp::handler::server::router::tool::ToolRouter<MemoryMcpServer>,
    /// `Arc` so rmcp's per-call handler clone shares one store (and, for the
    /// daemon store off Unix, one non-`Clone` bearer token).
    store: SharedMemoryStore,
    /// A cap this server puts on every append's trust label (DMD-250), on
    /// top of the caller's own. `dreamd mcp --bind` serves unauthenticated
    /// HTTP, so its appends are capped at `unknown`.
    trust_cap: Option<crate::labels::Label>,
    /// The registered client this server signs every append as (DMD-253),
    /// from `dreamd mcp --client` or `DREAMD_CLIENT`. `None` signs nothing.
    client: Option<Arc<crate::clients::ClientSigner>>,
    /// Test-only view of the Tantivy handle map the in-process store owns
    /// (WEG-252), so `search_nodes_reuses_index_handle_across_calls` can count
    /// entries.
    #[cfg(all(test, unix))]
    index_map: SharedIndexMap,
}

#[tool_router]
impl MemoryMcpServer {
    /// Wrap an in-process store around `pinned` and `index_map`, keeping the
    /// test-only handle on the same map.
    fn in_process(
        agent_root: Option<AgentRoot>,
        coordinator_tx: Option<mpsc::Sender<MemoryCoordinatorMsg>>,
        #[cfg(unix)] pinned: Option<PinnedIndex>,
        #[cfg(unix)] index_map: SharedIndexMap,
    ) -> Self {
        Self {
            tool_router: Self::tool_router(),
            trust_cap: None,
            client: None,
            #[cfg(all(test, unix))]
            index_map: index_map.clone(),
            store: Arc::new(InProcessStore::new(
                agent_root,
                coordinator_tx,
                #[cfg(unix)]
                pinned,
                #[cfg(unix)]
                index_map,
            )),
        }
    }

    /// The same server, with every append's trust label capped at `cap`
    /// (DMD-250). The cap only lowers a label.
    #[must_use]
    pub fn with_trust_cap(mut self, cap: crate::labels::Label) -> Self {
        self.trust_cap = Some(self.trust_cap.map_or(cap, |c| c.min(cap)));
        self
    }

    /// The same server, signing every append as the registered client
    /// `signer` names (DMD-253). The signature covers the append's body, so
    /// it works the same through the daemon proxy and in process.
    #[must_use]
    pub fn with_client_signer(mut self, signer: Option<Arc<crate::clients::ClientSigner>>) -> Self {
        self.client = signer;
        self
    }

    /// Create a new in-process memory MCP server with no agent root: recall
    /// is empty, append errors.
    pub fn new() -> Self {
        Self::in_process(
            None,
            None,
            #[cfg(unix)]
            None,
            #[cfg(unix)]
            new_index_map(),
        )
    }

    /// Create a read-only in-process server bound to a specific agent root:
    /// recall reads the index, append errors (no coordinator). The index opens
    /// lazily in the session's map, under its own project writer lock.
    pub fn with_agent_root(root: AgentRoot) -> Self {
        Self::in_process(
            Some(root),
            None,
            #[cfg(unix)]
            None,
            #[cfg(unix)]
            new_index_map(),
        )
    }

    /// Create an in-process server bound to an agent root and a live
    /// coordinator channel, with no index of its own.
    pub fn with_coordinator(root: AgentRoot, tx: mpsc::Sender<MemoryCoordinatorMsg>) -> Self {
        Self::in_process(
            Some(root),
            Some(tx),
            #[cfg(unix)]
            None,
            #[cfg(unix)]
            new_index_map(),
        )
    }

    /// Like [`Self::with_coordinator`] with `supervisor`'s coordinator, but
    /// pins the index handle that coordinator writes to, so appends and
    /// `search_nodes` share one `IndexWriter` (WEG-252 / watch topology), and
    /// a search first commits the coordinator's acked appends (BZR-1437). The
    /// handle is never evicted, unlike an entry in the lazy map.
    #[cfg(unix)]
    pub fn with_coordinator_and_index(
        root: AgentRoot,
        supervisor: &Supervisor,
        handle: Arc<TantivyIndexHandle>,
    ) -> Self {
        let pinned = PinnedIndex {
            index: handle,
            appends: supervisor.append_mark_handle(),
        };
        Self::in_process(
            Some(root),
            Some(supervisor.sender()),
            Some(pinned),
            new_index_map(),
        )
    }

    /// Create a daemon-backed server: tool calls are proxied to the running
    /// daemon over HTTP-over-UDS ([`DaemonStore::uds`]). `agent_root_header`
    /// must be the canonicalized project-root string (see `run_mcp_server`).
    /// A `404` names this process's launcher's `init` command (DRM-107).
    #[cfg(unix)]
    pub fn with_remote(sock_path: PathBuf, agent_root_header: String) -> Self {
        Self {
            tool_router: Self::tool_router(),
            trust_cap: None,
            client: None,
            store: Arc::new(DaemonStore::uds(
                sock_path,
                agent_root_header,
                crate::launcher::Launcher::from_env(),
            )),
            #[cfg(test)]
            index_map: new_index_map(),
        }
    }

    /// A server for a folder with no project store: both tools answer that
    /// the folder is not set up and name the setup command (DRM-101),
    /// for this process's launcher. Nothing is written and no daemon is
    /// called. `start` is where discovery began.
    #[cfg(unix)]
    pub fn not_set_up(start: &Path) -> Self {
        Self {
            tool_router: Self::tool_router(),
            trust_cap: None,
            client: None,
            store: Arc::new(NotSetUpStore::new(
                start,
                crate::launcher::Launcher::from_env(),
            )),
            #[cfg(test)]
            index_map: new_index_map(),
        }
    }

    /// Create a daemon-backed server off Unix: tool calls are proxied to the
    /// running daemon over loopback TCP, authenticated with `token`
    /// ([`DaemonStore::tcp`], AILAB-192). Mirrors `Self::with_remote`;
    /// `agent_root_header` must be the canonicalized project-root string (see
    /// `run_mcp_server`).
    ///
    /// A non-Unix `MemoryMcpServer` proxies to `dreamd watch`. It does not open
    /// its own index.
    #[cfg(not(unix))]
    pub fn with_remote_tcp(
        endpoint: DaemonEndpoint,
        token: AuthToken,
        agent_root_header: String,
    ) -> Self {
        Self {
            tool_router: Self::tool_router(),
            trust_cap: None,
            client: None,
            store: Arc::new(DaemonStore::tcp(
                endpoint,
                token,
                agent_root_header,
                crate::launcher::Launcher::from_env(),
            )),
        }
    }

    /// Test-only: how many Tantivy handles the in-process store's map holds.
    #[cfg(all(test, unix))]
    fn index_map_len(&self) -> usize {
        self.index_map.lock().expect("index map lock").len()
    }

    /// Search memory using BM25 × salience scoring, blending raw episodic
    /// events and consolidated semantic lessons in one ranking.
    ///
    /// Returns a ranked list of matching entries. Each hit carries a `source`
    /// field (`"episodic"` | `"semantic"`, [`crate::index::Layer::as_str`]);
    /// there is no layer/source request parameter.
    ///
    /// In-process recall reuses the session's `ProjectIndexMap` handle; it
    /// never opens an index per call (WEG-252).
    #[cfg(unix)]
    #[tool(
        description = "Search memory (events + lessons) at the start of the current task -- use when: the user's request, recall, did we discuss, what did we decide, previously decided. Hits mix raw events (source=episodic, recent/specific) and consolidated lessons (source=semantic, recurring patterns), ranked together by BM25 × salience. There is no layer argument. Each hit has an id: an evt_ id for an event, an lsn_ id for a lesson. Factor citations are on GET /api/v1/recall?explain=1 only; this tool does not take explain. Pass the user's request or a few words from it. Any text works: punctuation, code and paths are split into words, and quotes, colons, AND/OR, + and - are not operators. Every memory saved with append_node before the search is included, unless indexing it takes more than one second; then the search answers from what is already indexed. Recent memories rank higher by default; pass mode=exact to rank by text match alone, so an old exact detail is not buried, and to also search notes decay archived (those hits have archived: true) and captured tool output (obs_ ids, VERBATIM while the captured bytes are intact). Each hit has a tier: CITED when its x_source pointer resolves to the cited lines (this does not prove the note matches them), INFERRED for a lesson, REPORTED otherwise."
    )]
    async fn search_nodes(
        &self,
        Parameters(p): Parameters<SearchNodesParams>,
    ) -> Result<CallToolResult, McpError> {
        // DMD-254: recall as the registered client this server signs as, so
        // each hit's `trust.relayed` is set for it.
        let caller = self.client.as_ref().map(|c| c.selector());
        // DMD-130: an unknown label name is -32602 in both modes.
        let min_trust = p
            .min_trust
            .as_deref()
            .map(crate::trust::filter::parse_min_trust)
            .transpose()
            .map_err(crate::memory_store::MemoryStoreError::InvalidParams)?;
        // DMD-10: an unknown mode is -32602 in both modes, like min_trust.
        let mode = p
            .mode
            .as_deref()
            .map(crate::RecallMode::parse)
            .transpose()
            .map_err(crate::memory_store::MemoryStoreError::InvalidParams)?
            .unwrap_or_default();
        let json = self
            .store
            .recall_json_mode(
                &p.query,
                p.k.unwrap_or(DEFAULT_RECALL_K),
                caller,
                min_trust,
                mode,
            )
            .await?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    /// Search memory using BM25 × salience scoring, blending raw episodic
    /// events and consolidated semantic lessons (non-Unix).
    ///
    /// The daemon store proxies to the running daemon over loopback TCP
    /// (AILAB-192) — the same request the UDS transport sends, so the ranking,
    /// the `source` field and the `{"results":[...]}` envelope all come from the
    /// one server-side implementation and are forwarded verbatim.
    ///
    /// There is no local read path here. Recall is the daemon's. `dreamd mcp`
    /// on Windows does not open an in-process index.
    ///
    /// The description literal below must stay byte-identical to the unix copy
    /// above and to [`SEARCH_NODES_DESCRIPTION`].
    #[cfg(not(unix))]
    #[tool(
        description = "Search memory (events + lessons) at the start of the current task -- use when: the user's request, recall, did we discuss, what did we decide, previously decided. Hits mix raw events (source=episodic, recent/specific) and consolidated lessons (source=semantic, recurring patterns), ranked together by BM25 × salience. There is no layer argument. Each hit has an id: an evt_ id for an event, an lsn_ id for a lesson. Factor citations are on GET /api/v1/recall?explain=1 only; this tool does not take explain. Pass the user's request or a few words from it. Any text works: punctuation, code and paths are split into words, and quotes, colons, AND/OR, + and - are not operators. Every memory saved with append_node before the search is included, unless indexing it takes more than one second; then the search answers from what is already indexed. Recent memories rank higher by default; pass mode=exact to rank by text match alone, so an old exact detail is not buried, and to also search notes decay archived (those hits have archived: true) and captured tool output (obs_ ids, VERBATIM while the captured bytes are intact). Each hit has a tier: CITED when its x_source pointer resolves to the cited lines (this does not prove the note matches them), INFERRED for a lesson, REPORTED otherwise."
    )]
    async fn search_nodes(
        &self,
        Parameters(p): Parameters<SearchNodesParams>,
    ) -> Result<CallToolResult, McpError> {
        // DMD-254: recall as the registered client this server signs as, so
        // each hit's `trust.relayed` is set for it.
        let caller = self.client.as_ref().map(|c| c.selector());
        // DMD-130: an unknown label name is -32602 in both modes.
        let min_trust = p
            .min_trust
            .as_deref()
            .map(crate::trust::filter::parse_min_trust)
            .transpose()
            .map_err(crate::memory_store::MemoryStoreError::InvalidParams)?;
        // DMD-10: an unknown mode is -32602 in both modes, like min_trust.
        let mode = p
            .mode
            .as_deref()
            .map(crate::RecallMode::parse)
            .transpose()
            .map_err(crate::memory_store::MemoryStoreError::InvalidParams)?
            .unwrap_or_default();
        let json = self
            .store
            .recall_json_mode(
                &p.query,
                p.k.unwrap_or(DEFAULT_RECALL_K),
                caller,
                min_trust,
                mode,
            )
            .await?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    /// Append a new learning node to episodic memory.
    ///
    /// The entry is durably fsynced before this call returns. Writes
    /// `AGENT_LEARNINGS.jsonl` only -- `.agent/semantic/LESSONS.md` is the
    /// dream cycle's output, not this tool's.
    #[tool(
        description = "Append a raw episodic event -- use when: the user corrects you, the user states a decision, note that, remember, log this, save this lesson. Writes AGENT_LEARNINGS.jsonl, not LESSONS.md; lessons come from the dream cycle. Put the user's own words in content. One precise event beats several vague ones. Once this returns, search_nodes includes the event, unless indexing it takes more than one second."
    )]
    async fn append_node(
        &self,
        Parameters(p): Parameters<AppendNodeParams>,
    ) -> Result<CallToolResult, McpError> {
        let mut req: AppendRequest = p.into();
        apply_server_cap(&mut req, self.trust_cap);
        // DMD-253: the client proof comes from this process only, never from
        // the tool call. Signed last, over the body as it will be sent.
        req.client_auth = None;
        // Signed appends of this client go out one at a time, in the order
        // they were signed, so none reads `replayed` when tool calls overlap.
        let _turn = match &self.client {
            Some(signer) => Some(signer.in_order().await),
            None => None,
        };
        if let Some(signer) = &self.client {
            req.client_auth = signer.sign(&req.body_sha256());
        }
        let response = self.store.append(req).await?;
        Ok(CallToolResult::success(vec![ContentBlock::text(
            serde_json::to_string(&response)
                .unwrap_or_else(|_| r#"{"error":"serialize failed"}"#.to_string()),
        )]))
    }
}

/// Lower `req`'s trust cap to the server's `cap` (DMD-250): the lower of the
/// two, so neither the caller nor the server can raise the other's.
fn apply_server_cap(req: &mut AppendRequest, cap: Option<crate::labels::Label>) {
    if let Some(cap) = cap {
        let lowest = req
            .trust_cap
            .as_deref()
            .map_or(cap, |c| crate::labels::Label::from_cap(c).min(cap));
        req.trust_cap = Some(lowest.as_str().to_owned());
    }
}

/// MCP has no pinned argument, so every MCP append is unpinned.
impl From<AppendNodeParams> for AppendRequest {
    fn from(p: AppendNodeParams) -> Self {
        AppendRequest {
            content: p.content,
            source_harness: p.source_harness,
            skill_action: p.skill_action,
            pain: p.pain,
            importance: p.importance,
            client_dedup_key: p.client_dedup_key,
            pinned: false,
            trust_cap: p.trust_cap,
            content_origin: p.content_origin,
            client_auth: None,
            x_source: p.x_source,
        }
    }
}

#[tool_handler]
impl ServerHandler for MemoryMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("dreamd-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                r#"dreamd memory server -- search and append agent memory (events + lessons).

WHEN TO CALL search_nodes
- At the start of the current task, with the user's request as the query
- Session start on any domain you have worked in before (language, framework, project area)
- Before reasoning from scratch on a topic; you may already have a relevant note
- Any text works: the user's own words, code, paths; nothing is query syntax
- Hits may be raw events (source=episodic) or consolidated lessons (source=semantic); there is no layer filter
- If a hit overlaps the task, quote one line and its id. If the search is empty, say nothing about memory

WHEN TO CALL append_node
- When the user corrects you or states a decision; put those same words in content
- End of session: capture discoveries, constraints, and non-obvious patterns
- Mid-session: anything that would have saved 10+ minutes if known at the start
- One precise node beats several vague ones

skill_action FORMAT
- Lowercase [a-z0-9_] segments joined by "::" -- no dots, hyphens, or slashes
- Examples: "rust::async::tokio", "echos::audit_pattern", "python::benchmark"
- Max 256 bytes

SCORES (0-10)
- importance: how broadly applicable across sessions (8+ changes behavior on familiar domains)
- pain: how disruptive if unknown (8+ causes bugs, rework, or failed attempts)

client_dedup_key
- Optional, and only for retrying one write: resend the same key with the same arguments
- A key matches one learning; the same key with different content is stored as a new record
- Derive it from the content or use a per-attempt id; never one key per topic or per session
- Keys are forgotten when the MCP server or the daemon restarts

DO NOT STORE
- Task status, progress notes, or ephemeral in-session state
- Anything directly readable from docs, source, or git log
- Conversation summaries or role-play context"#,
            )
    }
}

impl Default for MemoryMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

// Daemon socket resolution. Request building and sending for the daemon
// proxy live in `crate::memory_store` (BZR-173).

/// Resolve the path to the daemon Unix socket.
///
/// Priority:
/// 1. `$DREAMD_SOCK` env var (override for testing / custom installs).
/// 2. `DaemonHome::new(~/.agent).socket_path()`.
#[cfg(unix)]
fn resolve_sock_path() -> Result<PathBuf, McpRunError> {
    crate::daemon_client::resolve_daemon_socket().map_err(|e| match e {
        crate::daemon_client::SockPathError::RelativeSockPath(p) => McpRunError::InvalidSockPath(p),
        crate::daemon_client::SockPathError::NoHome => McpRunError::NoHome,
    })
}

// Public entry point

/// Start the MCP server process.
///
/// Not set up (DRM-101): if no project store is found from `cwd` upward (the
/// daemon home never counts), serve [`MemoryMcpServer::not_set_up`] in both
/// modes. Both tools answer that the folder is not set up, nothing is written,
/// and the daemon socket is never connected. `DREAMD_SOCK` is still checked
/// first, so a bad one fails the start in every folder.
///
/// Daemon proxy ([`DaemonStore::uds`]): if the daemon socket is
/// reachable, serve the MCP tool surface over stdio backed by an HTTP-over-UDS
/// client to the daemon ([`MemoryMcpServer::with_remote`]) and return when the
/// session ends.
///
/// In-process fallback: if the daemon is not running, serve MCP tool calls
/// in-process using [`MemoryMcpServer`]. This fallback is Unix-only, and this is
/// the Unix `run_mcp_server`: the `not(unix)` twin below is proxy-or-refuse,
/// because it has no durable local write path (AILAB-192).
///
/// Privacy disclosure ([`DR413_DISCLOSURE`]) is printed to stderr whenever no
/// `.agent/` store is found from `cwd` upward.
///
/// Shutdown is driven by the stdio transport: `rmcp::transport::stdio()` reads
/// stdin, and when the MCP client closes it (stdin EOF — the conventional stdio
/// shutdown signal), the transport loop ends. After a normal session (post
/// `initialize`), `svc.waiting()` resolves `Ok(())` and this returns 0 — so
/// `dreamd mcp` self-exits cleanly on disconnect with no orphaned process. A
/// disconnect *before* `initialize` surfaces as a `.serve()` error (non-zero
/// exit) but still terminates promptly. Do not wrap `svc.waiting()` in anything
/// that would block EOF from completing it; the in-process branch relies on
/// `waiting()` returning so the project runtime shuts down. Both paths are
/// regression-tested in `dreamd-cli/tests/mcp_stdin_eof.rs`.
///
/// `listen` is `dreamd mcp --bind` / `--insecure` (AILAB-206). `None` is the
/// stdio transport described above. `Some` binds through `bind_listen`
/// *before* anything else — no disclosure, no socket probe, no Tantivy — so a
/// refused address is [`McpRunError::Bind`] with nothing opened; then the same
/// choice (daemon store, in-process store, or the not-set-up store) is
/// served over Streamable HTTP
/// (`http::serve_streamable_http`) until Ctrl-C or SIGTERM, not stdin EOF. In a
/// build without the `mcp-http` feature `Some` is
/// [`McpRunError::HttpTransportNotBuilt`], equally before anything opens.
#[cfg(unix)]
pub async fn run_mcp_server(cwd: &Path, listen: Option<WatchListen>) -> Result<(), McpRunError> {
    run_mcp_server_as(cwd, listen, None).await
}

/// [`run_mcp_server`], signing every append as the registered client
/// `client` names, by name or id (DMD-253). A name no active client has is
/// a warning on stderr and the appends go unsigned; nothing is refused.
#[cfg(unix)]
pub async fn run_mcp_server_as(
    cwd: &Path,
    listen: Option<WatchListen>,
    client: Option<String>,
) -> Result<(), McpRunError> {
    let transport = Transport::bind(listen).await?;

    // One discovery decides the store; the daemon home never counts (DRM-101).
    // With no store, the privacy disclosure is the "first run" signal for MCP
    // harness users.
    let found = AgentRoot::discover(cwd);
    if found.is_err() {
        eprintln!("{DR413_DISCLOSURE}");
    }

    // Resolve daemon socket path. A bad `DREAMD_SOCK` fails the start with or
    // without a store.
    let sock_path = resolve_sock_path()?;

    // No store: both tools answer that the folder is not set up, in daemon
    // mode too. Nothing is written and no daemon is called (DRM-101).
    let Ok(root) = found else {
        eprintln!(
            "dreamd mcp: no .agent/ store in {} or a folder above it — answering \"not set up\"",
            cwd.display()
        );
        return transport.serve(MemoryMcpServer::not_set_up(cwd)).await;
    };
    let signer = client_signer(&root, client);

    // Daemon proxy: if reachable over UDS, serve MCP backed by the daemon
    // store.
    match tokio::net::UnixStream::connect(&sock_path).await {
        Ok(probe) => {
            // The connect only probes reachability, so close it here. Each
            // tool call opens its own short-lived connection. `Ok(_)` would
            // not close it: the stream would live until this `match` ends,
            // after `serve` returns, and hold one idle daemon connection for
            // the whole session (BZR-1534).
            drop(probe);

            // Derive the X-Agent-Root header from the discovered project
            // root, canonicalized to match `RegistryCache::resolve`'s
            // server-side lookup (registry roots are stored canonicalized —
            // see registry.rs). A folder with no store never gets here
            // (DRM-101).
            let agent_root_header: String = std::fs::canonicalize(root.project_root())
                .unwrap_or_else(|_| root.project_root().to_path_buf())
                .to_string_lossy()
                .into_owned();
            eprintln!(
                "dreamd mcp: daemon reachable at {} — serving Remote (daemon proxy), agent root: {agent_root_header}",
                sock_path.display()
            );
            return transport
                .serve(
                    MemoryMcpServer::with_remote(sock_path, agent_root_header)
                        .with_client_signer(signer),
                )
                .await;
        }
        Err(_) => {
            // Daemon not running — fall through to in-process server.
            tracing::debug!(
                "dreamd mcp: daemon not found at {} — running in-process",
                sock_path.display()
            );
        }
    }

    // In-process MCP server over the chosen transport, on the store found
    // above (a folder with no store was answered "not set up" before the
    // probe, DRM-101). Open the project's runtime the way `run_watch` boots
    // its project: the project writer lock (which recovers a crashed cycle),
    // one Tantivy handle for live append indexing and search_nodes reuse
    // (WEG-252), and a coordinator wired to it so append_node dispatches
    // durably. The runtime outlives the serve call and is shut down after the
    // transport returns (stdio: svc.waiting(); HTTP: the shutdown signal). A
    // project another dreamd writes is refused here.
    let runtime = ProjectRuntime::open(&root, WriterKind::Mcp)
        .map_err(|e| McpRunError::Service(e.to_string()))?;
    let server = MemoryMcpServer::with_coordinator_and_index(
        root,
        runtime.supervisor(),
        Arc::clone(runtime.index()),
    )
    .with_client_signer(signer);
    let served = transport.serve(server).await;
    runtime.shutdown().await;
    served?;
    Ok(())
}

/// Non-Unix [`run_mcp_server`]: daemon proxy over loopback TCP, or refuse
/// (AILAB-192).
///
/// Three preconditions, all required, checked in this order:
///
/// 1. [`resolve_daemon_tcp`](crate::daemon_client::resolve_daemon_tcp) — the
///    daemon published a loopback address to `~/.agent/server.json`. A forged
///    non-loopback host never gets here: `read_server_json` refuses it.
/// 2. [`read_auth_token`](crate::daemon_client::read_auth_token) on
///    `~/.agent/auth.json` — the bearer credential the daemon's only auth layer
///    wants. Minted by `dreamd service install` (AILAB-203); this never writes
///    it.
/// 3. [`tcp_endpoint_is_live`](crate::daemon_client::tcp_endpoint_is_live) — a
///    bounded connect, because a `server.json` a killed watch left behind still
///    parses.
///
/// All three pass → serve a `DaemonStore::tcp` over the chosen transport, as
/// the Unix path serves a `DaemonStore::uds`. Any one fails →
/// [`McpRunError::Unsupported`], which `dreamd mcp` maps to exit 2.
///
/// There is deliberately **no in-process fallback** off Unix: this path never
/// calls `Supervisor::start` and never constructs an `InProcessStore`
/// (AILAB-174). `dreamd watch` is the writer there, and the only one that can
/// persist, hence "proxy or refuse". Refusing is the honest answer; a silent
/// lossy accept is not.
///
/// `listen` (AILAB-206) changes the transport and nothing above: the listener
/// is bound first, as on Unix, and the three preconditions still decide
/// between a `DaemonStore::tcp` and [`McpRunError::Unsupported`]. `--bind` is
/// not a back door to an in-process store.
#[cfg(not(unix))]
pub async fn run_mcp_server(cwd: &Path, listen: Option<WatchListen>) -> Result<(), McpRunError> {
    run_mcp_server_as(cwd, listen, None).await
}

/// Non-Unix [`run_mcp_server`], signing every append as the registered
/// client `client` names (DMD-253).
#[cfg(not(unix))]
pub async fn run_mcp_server_as(
    cwd: &Path,
    listen: Option<WatchListen>,
    client: Option<String>,
) -> Result<(), McpRunError> {
    use crate::daemon_client::{read_auth_token, resolve_daemon_tcp, tcp_endpoint_is_live};

    let transport = Transport::bind(listen).await?;

    let Ok(endpoint) = resolve_daemon_tcp() else {
        return Err(McpRunError::Unsupported);
    };
    let auth_json = match dirs::home_dir() {
        Some(home) => crate::layout::DaemonHome::new(home.join(".agent")).auth_json(),
        None => return Err(McpRunError::Unsupported),
    };
    let Ok(token) = read_auth_token(&auth_json) else {
        return Err(McpRunError::Unsupported);
    };
    if !tcp_endpoint_is_live(&endpoint) {
        return Err(McpRunError::Unsupported);
    }

    // Derive the X-Agent-Root header exactly as the Unix path does: the
    // discovered project root, canonicalized to match `RegistryCache::resolve`'s
    // server-side lookup (registry roots are stored canonicalized — see
    // registry.rs). No `.agent/` in ancestry → send the cwd; remote calls then
    // 404, which is the correct "not registered" signal.
    let found = AgentRoot::discover(cwd);
    let signer = found
        .as_ref()
        .ok()
        .and_then(|root| client_signer(root, client));
    let agent_root_header: String = match found {
        Ok(root) => std::fs::canonicalize(root.project_root())
            .unwrap_or_else(|_| root.project_root().to_path_buf())
            .to_string_lossy()
            .into_owned(),
        Err(_) => cwd.to_string_lossy().into_owned(),
    };
    // Address and project root only — never the token.
    eprintln!(
        "dreamd mcp: daemon reachable at {} — serving Remote (daemon proxy), agent root: {agent_root_header}",
        endpoint.socket_addr()
    );

    transport
        .serve(
            MemoryMcpServer::with_remote_tcp(endpoint, token, agent_root_header)
                .with_client_signer(signer),
        )
        .await
}

/// The signer for `client` in `root`'s store, or `None` with no client.
fn client_signer(
    root: &AgentRoot,
    client: Option<String>,
) -> Option<Arc<crate::clients::ClientSigner>> {
    let client = client
        .map(|c| c.trim().to_owned())
        .filter(|c| !c.is_empty())?;
    eprintln!("dreamd mcp: signing appends as registered client {client:?}");
    Some(Arc::new(crate::clients::ClientSigner::new(
        root.clone(),
        client,
    )))
}

/// The line `dreamd mcp` writes to stderr when stdin is a terminal and the
/// transport is stdio (DRM-151): a hand-run server otherwise looks hung.
pub fn stdio_terminal_hint(launcher: crate::launcher::Launcher) -> String {
    format!(
        "dreamd mcp: MCP server on stdio, waiting for a harness. To connect Claude Code or Cursor, run `{}`. Ctrl-C quits.",
        launcher.command("setup")
    )
}

/// Which transport a [`run_mcp_server`] call serves its [`MemoryMcpServer`]
/// over, decided (and, for HTTP, bound) before the backend is chosen.
enum Transport {
    /// Default: JSON-RPC over stdin/stdout, ending on stdin EOF.
    Stdio,
    /// `--bind` (AILAB-206): Streamable HTTP at `/mcp` on an already-bound
    /// listener, ending on Ctrl-C / SIGTERM.
    #[cfg(feature = "mcp-http")]
    Http {
        listener: tokio::net::TcpListener,
        insecure: bool,
    },
}

impl Transport {
    /// `None` is stdio. `Some` binds through `bind_listen` — the one bind
    /// policy `dreamd watch` also uses — so the refusal happens here, before
    /// the caller opens anything. Without the `mcp-http` feature `Some` is
    /// [`McpRunError::HttpTransportNotBuilt`], also before anything binds.
    async fn bind(listen: Option<WatchListen>) -> Result<Self, McpRunError> {
        let Some(listen) = listen else {
            return Ok(Transport::Stdio);
        };
        #[cfg(feature = "mcp-http")]
        {
            Ok(Transport::Http {
                listener: bind_listen(listen).await.map_err(McpRunError::from_bind)?,
                insecure: listen.insecure,
            })
        }
        #[cfg(not(feature = "mcp-http"))]
        {
            let _ = listen;
            Err(McpRunError::HttpTransportNotBuilt)
        }
    }

    /// Serve `server` until the session (stdio) or the process (HTTP) ends.
    ///
    /// In the stdio arm `svc.waiting()` must resolve on stdin EOF
    /// (`mcp_stdin_eof.rs`), so nothing wraps it.
    ///
    /// Every stdio path ends here, after its banner and mode line, so when
    /// stdin is a terminal the [`stdio_terminal_hint`] line is the last one
    /// before the server waits (DRM-151). It goes to stderr: stdout is
    /// JSON-RPC only. `eprintln!` holds the stderr lock for that one line.
    async fn serve(self, server: MemoryMcpServer) -> Result<(), McpRunError> {
        match self {
            Transport::Stdio => {
                if std::io::stdin().is_terminal() {
                    eprintln!(
                        "{}",
                        stdio_terminal_hint(crate::launcher::Launcher::from_env())
                    );
                }
                let svc = server
                    .serve(rmcp::transport::stdio())
                    .await
                    .map_err(|e| McpRunError::Service(e.to_string()))?;
                svc.waiting()
                    .await
                    .map_err(|e| McpRunError::Service(e.to_string()))?;
                Ok(())
            }
            #[cfg(feature = "mcp-http")]
            Transport::Http { listener, insecure } => {
                // DMD-250: no auth on this transport, so every append it
                // takes reads `unknown`.
                let server = server.with_trust_cap(crate::labels::Label::Unknown);
                http::serve_streamable_http(server, listener, insecure).await
            }
        }
    }
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_store::{build_learn_request, build_recall_request};
    use dreamd_protocol::{AgentLearning, EventId};
    use http_body_util::BodyExt;

    /// Serializes the two `resolve_sock_path` tests, which both mutate the
    /// process-global `DREAMD_SOCK` env var. Without this, Rust's parallel
    /// in-process test runner races them.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn mcp_initialize_server_info_version_matches_cargo_pkg_version() {
        use rmcp::ServerHandler;

        let info = MemoryMcpServer::new().get_info();
        assert_eq!(info.server_info.name, "dreamd-mcp");
        assert_eq!(
            info.server_info.version,
            env!("CARGO_PKG_VERSION"),
            "MCP initialize serverInfo.version must track dreamd-cli build version"
        );
    }

    /// AILAB-191: the `search_nodes` copy must keep the v1 (AILAB-357) trigger
    /// phrases *and* teach agents that hits are blended, distinguished by the
    /// existing `source` JSON field rather than by a request argument.
    #[test]
    fn search_nodes_description_names_both_sources() {
        for needle in [
            "source=episodic",
            "source=semantic",
            "no layer",
            // BZR-1468: every hit carries its stored id.
            "Each hit has an id",
            // v1 trigger phrases (AILAB-357) -- must survive the rewrite.
            "recall",
            "did we discuss",
            "what did we decide",
            "previously decided",
            "current task",
            // BZR-1437: what a search sees of earlier appends, and its bound.
            "saved with append_node before the search is included",
            "more than one second",
            // DMD-10: the exact mode and the archived mark.
            "mode=exact",
            "archived: true",
        ] {
            assert!(
                SEARCH_NODES_DESCRIPTION.contains(needle),
                "SEARCH_NODES_DESCRIPTION must contain {needle:?}: {SEARCH_NODES_DESCRIPTION}"
            );
        }
    }

    /// DMD-250: `dreamd mcp --bind` caps every append at `unknown`; a caller's
    /// own cap stays when it is lower, and no cap is added without one.
    #[test]
    fn the_server_cap_only_lowers() {
        use crate::labels::Label;
        let req = |cap: Option<&str>| AppendRequest {
            x_source: None,
            content: "c".into(),
            source_harness: "h".into(),
            skill_action: "rust::x".into(),
            pain: None,
            importance: None,
            client_dedup_key: None,
            pinned: false,
            trust_cap: cap.map(str::to_owned),
            content_origin: None,
            client_auth: None,
        };
        for (caller, server, want) in [
            (None, None, None),
            (Some("legacy"), None, Some("legacy")),
            (None, Some(Label::Unknown), Some("unknown")),
            (Some("daemon"), Some(Label::Unknown), Some("unknown")),
            (Some("legacy"), Some(Label::LocalUnverified), Some("legacy")),
            (Some("bogus"), Some(Label::Daemon), Some("unknown")),
        ] {
            let mut r = req(caller);
            apply_server_cap(&mut r, server);
            assert_eq!(r.trust_cap.as_deref(), want, "{caller:?} {server:?}");
        }
        let server = MemoryMcpServer::new()
            .with_trust_cap(Label::LocalUnverified)
            .with_trust_cap(Label::Daemon);
        assert_eq!(server.trust_cap, Some(Label::LocalUnverified));
    }

    /// AILAB-191: `append_node` writes an episodic event to
    /// `AGENT_LEARNINGS.jsonl` (`layout.rs` `learnings_path`). It never writes
    /// `.agent/semantic/LESSONS.md` -- that is the dream cycle's output -- so
    /// the copy must not name LESSONS.md as the destination.
    #[test]
    fn append_node_description_writes_events_not_lessons() {
        assert!(
            APPEND_NODE_DESCRIPTION.contains("AGENT_LEARNINGS.jsonl"),
            "APPEND_NODE_DESCRIPTION must name the real write target: {APPEND_NODE_DESCRIPTION}"
        );
        assert!(
            APPEND_NODE_DESCRIPTION.contains("not LESSONS.md"),
            "APPEND_NODE_DESCRIPTION must disclaim LESSONS.md: {APPEND_NODE_DESCRIPTION}"
        );
        assert!(
            APPEND_NODE_DESCRIPTION.contains("corrects"),
            "APPEND_NODE_DESCRIPTION must invite a correction: {APPEND_NODE_DESCRIPTION}"
        );
        assert!(
            APPEND_NODE_DESCRIPTION.contains("decision"),
            "APPEND_NODE_DESCRIPTION must invite a decision: {APPEND_NODE_DESCRIPTION}"
        );
        assert!(
            APPEND_NODE_DESCRIPTION.contains("search_nodes includes the event, unless indexing"),
            "APPEND_NODE_DESCRIPTION must say when a search sees the event (BZR-1437): \
             {APPEND_NODE_DESCRIPTION}"
        );
        for forbidden in ["Writes LESSONS.md", "to LESSONS.md", "into LESSONS.md"] {
            assert!(
                !APPEND_NODE_DESCRIPTION.contains(forbidden),
                "APPEND_NODE_DESCRIPTION must not present LESSONS.md as the destination \
                 ({forbidden:?}): {APPEND_NODE_DESCRIPTION}"
            );
        }
    }

    /// AILAB-191: rmcp 1.7 forces string literals in `#[tool(description)]`
    /// (`rmcp-macros-1.7.0/src/tool.rs:85` -- darling `Option<String>`), so the
    /// literal bytes are duplicated. This binds the shipped `Tool.description`
    /// back to the const on whichever `cfg` compiled, so unix and `not(unix)`
    /// cannot drift from each other or from the const.
    #[test]
    fn tool_attr_descriptions_match_description_consts() {
        assert_eq!(
            MemoryMcpServer::search_nodes_tool_attr()
                .description
                .as_deref(),
            Some(SEARCH_NODES_DESCRIPTION),
            "search_nodes #[tool(description)] literal drifted from SEARCH_NODES_DESCRIPTION"
        );
        assert_eq!(
            MemoryMcpServer::append_node_tool_attr()
                .description
                .as_deref(),
            Some(APPEND_NODE_DESCRIPTION),
            "append_node #[tool(description)] literal drifted from APPEND_NODE_DESCRIPTION"
        );
    }

    /// DRM-109 test 6: the `search_nodes` input schema's `k` says its maximum
    /// and its default as numbers, not as a rustdoc link.
    #[test]
    fn search_nodes_k_schema_names_default_and_maximum() {
        use crate::ingress::MAX_RECALL_K;

        let tool = MemoryMcpServer::search_nodes_tool_attr();
        let k = &tool.input_schema["properties"]["k"];
        assert_eq!(k["maximum"], serde_json::json!(MAX_RECALL_K), "{k}");
        let description = k["description"].as_str().expect("k has a description");
        assert!(
            description.contains(&format!("default {DEFAULT_RECALL_K}")),
            "{description}"
        );
        assert!(
            description.contains(&format!("0 to {MAX_RECALL_K}")),
            "{description}"
        );
        assert!(!description.contains("DEFAULT_RECALL_K"), "{description}");
    }

    /// AILAB-191: server instructions must not contradict the tool copy -- the
    /// WHEN TO CALL search_nodes block names the `source` field too.
    #[test]
    fn get_info_instructions_mention_source_field() {
        use rmcp::ServerHandler;

        let instructions = MemoryMcpServer::new()
            .get_info()
            .instructions
            .expect("server instructions present");
        assert!(
            instructions.contains("source=episodic"),
            "instructions must name source=episodic: {instructions}"
        );
        assert!(
            instructions.contains("source=semantic"),
            "instructions must name source=semantic: {instructions}"
        );
    }

    /// DRM-106 test 7: the instructions teach a key for retrying one write,
    /// line for line, and no longer a per-topic slug.
    #[test]
    fn instructions_teach_a_retry_key() {
        use rmcp::ServerHandler;

        let instructions = MemoryMcpServer::new()
            .get_info()
            .instructions
            .expect("server instructions present");
        for want in [
            "- Optional, and only for retrying one write: resend the same key with the same arguments",
            "- A key matches one learning; the same key with different content is stored as a new record",
            "- Derive it from the content or use a per-attempt id; never one key per topic or per session",
            "- Keys are forgotten when the MCP server or the daemon restarts",
        ] {
            assert!(
                instructions.lines().any(|line| line == want),
                "missing the line {want:?}: {instructions}"
            );
        }
        assert!(
            !instructions.contains("stable slug"),
            "no per-topic slug: {instructions}"
        );
    }

    /// DRM-153 test 10 (LP-MCP-12): the instructions send agents to no HTTP
    /// endpoint, since no MCP tool reaches one, and keep both score lines.
    #[test]
    fn instructions_name_no_preferences_endpoint() {
        use rmcp::ServerHandler;

        let instructions = MemoryMcpServer::new()
            .get_info()
            .instructions
            .expect("server instructions present");
        assert!(!instructions.contains("preferences"), "{instructions}");
        assert!(!instructions.contains("/api/v1/"), "{instructions}");
        for want in [
            "- importance: how broadly applicable across sessions (8+ changes behavior on familiar domains)",
            "- pain: how disruptive if unknown (8+ causes bugs, rework, or failed attempts)",
        ] {
            assert!(
                instructions.lines().any(|line| line == want),
                "missing the line {want:?}: {instructions}"
            );
        }
    }

    /// DRM-108 test 6: the `search_nodes` copy and the instructions name no
    /// grammar: any text works, and nothing asks for a count of keywords.
    #[test]
    fn search_nodes_description_names_no_syntax() {
        use rmcp::ServerHandler;

        assert!(
            SEARCH_NODES_DESCRIPTION.contains(
                "Pass the user's request or a few words from it. Any text works: punctuation, \
                 code and paths are split into words, and quotes, colons, AND/OR, + and - are \
                 not operators."
            ),
            "{SEARCH_NODES_DESCRIPTION}"
        );
        for gone in ["query syntax", "a colon"] {
            assert!(
                !SEARCH_NODES_DESCRIPTION.contains(gone),
                "{gone:?}: {SEARCH_NODES_DESCRIPTION}"
            );
        }
        let instructions = MemoryMcpServer::new()
            .get_info()
            .instructions
            .expect("server instructions present");
        assert!(
            instructions.lines().any(|line| line
                == "- Any text works: the user's own words, code, paths; nothing is query syntax"),
            "{instructions}"
        );
        assert!(!instructions.contains("2-4 keywords"), "{instructions}");
    }

    /// DRM-151 test 1: the terminal hint names the launcher's own `setup`
    /// command, so a shim user is told the `npx` form.
    #[test]
    fn stdio_terminal_hint_names_the_launchers_setup() {
        use crate::launcher::Launcher;

        assert_eq!(
            stdio_terminal_hint(Launcher::Binary),
            "dreamd mcp: MCP server on stdio, waiting for a harness. To connect Claude Code or \
             Cursor, run `dreamd setup`. Ctrl-C quits."
        );
        assert_eq!(
            stdio_terminal_hint(Launcher::Npx),
            "dreamd mcp: MCP server on stdio, waiting for a harness. To connect Claude Code or \
             Cursor, run `npx -y dreamd-mcp setup`. Ctrl-C quits."
        );
    }

    /// AILAB-174: the Windows refusal copy is a product string (`dreamd mcp`
    /// exits 2 on it). Pin it here so `docs/windows.md` stays true.
    #[test]
    fn unsupported_display_points_at_watch() {
        assert_eq!(
            McpRunError::Unsupported.to_string(),
            "start `dreamd watch` before `dreamd mcp`; there is no in-process server on Windows (see docs/windows.md)"
        );
    }

    /// AILAB-206: without the `mcp-http` feature, `--bind` is refused before
    /// anything binds or opens. The requested loopback port is held, so a bind
    /// *attempt* would come back as `Io(AddrInUse)` instead.
    #[cfg(not(feature = "mcp-http"))]
    #[tokio::test]
    async fn bind_without_the_mcp_http_feature_is_refused_before_binding() {
        let held =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).expect("hold a port");
        let requested = held.local_addr().expect("held addr");
        let dir = tempfile::tempdir().expect("tempdir");
        let result = run_mcp_server(
            dir.path(),
            Some(WatchListen {
                bind: Some(requested),
                insecure: false,
            }),
        )
        .await;
        assert!(
            matches!(result, Err(McpRunError::HttpTransportNotBuilt)),
            "expected HttpTransportNotBuilt, got {result:?}"
        );
        drop(held);
    }

    #[test]
    fn http_transport_not_built_names_the_feature() {
        let line = McpRunError::HttpTransportNotBuilt.to_string();
        assert!(line.contains("--bind"), "{line}");
        assert!(line.contains("--features mcp-http"), "{line}");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_sock_path_relative_env_returns_error() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::set_var("DREAMD_SOCK", "relative/path.sock");
        let result = resolve_sock_path();
        std::env::remove_var("DREAMD_SOCK");
        assert!(matches!(result, Err(McpRunError::InvalidSockPath(_))));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_sock_path_absolute_env_passes() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::set_var("DREAMD_SOCK", "/tmp/test.sock");
        let result = resolve_sock_path();
        std::env::remove_var("DREAMD_SOCK");
        assert_eq!(result.unwrap(), PathBuf::from("/tmp/test.sock"));
    }

    /// Create a tempdir with the minimal `.agent/episodic/` layout so that
    /// `AgentRoot::discover` and `TantivyIndexHandle::open` both succeed.
    fn setup_agent_root(dir: &std::path::Path) -> AgentRoot {
        let root = AgentRoot::new(dir);
        std::fs::create_dir_all(root.episodic_dir()).expect("create episodic dir");
        root
    }

    /// One project writer token per root per test; every open and start on
    /// that root in the test borrows it.
    #[cfg(unix)]
    fn writer_lock(root: &AgentRoot) -> crate::writer_lock::WriterLock {
        crate::writer_lock::WriterLock::acquire(root, WriterKind::Watch)
            .expect("project writer lock")
    }

    /// Write `learning` to the episodic log, as the coordinator does before it
    /// hands the indexer an `Append`. A seeded index then matches its log, and
    /// the next open's coverage pass keeps the docs (BZR-1236).
    #[cfg(unix)]
    fn append_to_log(root: &AgentRoot, learning: &AgentLearning) {
        use std::io::Write as _;
        let mut line = serde_json::to_string(learning).expect("serialize learning");
        line.push('\n');
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.episodic_jsonl())
            .expect("open episodic log")
            .write_all(line.as_bytes())
            .expect("append to episodic log");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn search_nodes_empty_store_returns_empty() {
        use rmcp::handler::server::wrapper::Parameters;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());

        let server = MemoryMcpServer::with_agent_root(root);
        let result = server
            .search_nodes(Parameters(SearchNodesParams {
                query: "rust".to_string(),
                k: Some(3),
                min_trust: None,
                mode: None,
            }))
            .await
            .expect("search_nodes ok");

        let text = result
            .content
            .iter()
            .find_map(|c| c.as_text().map(|t| t.text.as_str()))
            .expect("text content present");

        let parsed: serde_json::Value = serde_json::from_str(text).expect("valid json");
        let results = parsed["results"].as_array().expect("results array");
        assert!(
            results.is_empty(),
            "empty index must return empty results; got: {parsed:?}"
        );
    }

    /// WEG-252: repeated in-process `search_nodes` must reuse one Tantivy handle
    /// (one IndexWriter allocation), not open-per-call.
    #[cfg(unix)]
    #[tokio::test]
    async fn search_nodes_reuses_index_handle_across_calls() {
        use rmcp::handler::server::wrapper::Parameters;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());

        let server = MemoryMcpServer::with_agent_root(root);
        assert_eq!(server.index_map_len(), 0, "map starts empty");

        for _ in 0..3 {
            server
                .search_nodes(Parameters(SearchNodesParams {
                    query: "rust".to_string(),
                    k: Some(3),
                    min_trust: None,
                    mode: None,
                }))
                .await
                .expect("search_nodes ok");
        }

        assert_eq!(
            server.index_map_len(),
            1,
            "in-process search_nodes must reuse a single ProjectIndexMap entry (no per-call open)"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn search_nodes_seeded_index_returns_results() {
        use crate::server::tantivy_handle::{
            IndexerMsg, TantivyIndexHandle, DEFAULT_COMMIT_CADENCE,
        };
        use chrono::{DateTime, Utc};
        use dreamd_protocol::{AgentLearning, EventId};
        use rmcp::handler::server::wrapper::Parameters;
        use tokio::sync::oneshot;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());

        // Seed two learnings via the indexer so they are committed before recall.
        {
            let lock = writer_lock(&root);
            let handle = TantivyIndexHandle::open(&root, &lock, DEFAULT_COMMIT_CADENCE)
                .expect("open handle");
            let tx = handle.sender();

            for (suffix, content) in [
                ('0', "rust async tokio channel"),
                ('1', "rust borrow checker lifetime"),
            ] {
                let raw_id = format!("evt_01ARZ3NDEKTSV4RRFFQ69G5FA{suffix}");
                let id = EventId::parse(&raw_id).expect("valid event id");
                let learning = AgentLearning {
                    x_source: None,
                    schema_version: "1.0.0".to_string(),
                    id: id.clone(),
                    timestamp: DateTime::parse_from_rfc3339("2026-05-22T10:00:00Z")
                        .unwrap()
                        .with_timezone(&Utc),
                    pain: 7.0,
                    importance: 8.0,
                    pinned: false,
                    skill_action: "rust.tokio".to_string(),
                    source_harness: "test-harness".to_string(),
                    content: content.to_string(),
                };
                append_to_log(&root, &learning);
                tx.send(IndexerMsg::Append {
                    event_id: id,
                    learning,
                })
                .await
                .expect("send append");
            }

            // Flush to ensure the commit lands before the query.
            let (ack_tx, ack_rx) = oneshot::channel();
            tx.send(IndexerMsg::Flush { ack: ack_tx })
                .await
                .expect("send flush");
            ack_rx.await.expect("flush ack recv").expect("flush ok");

            drop(tx);
            handle.shutdown().await.expect("shutdown");
        }

        // Now query via search_nodes.
        let server = MemoryMcpServer::with_agent_root(root);
        let result = server
            .search_nodes(Parameters(SearchNodesParams {
                query: "rust tokio async".to_string(),
                k: Some(5),
                min_trust: None,
                mode: None,
            }))
            .await
            .expect("search_nodes ok");

        let text = result
            .content
            .iter()
            .find_map(|c| c.as_text().map(|t| t.text.clone()))
            .expect("text content present");

        let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        let results = parsed["results"].as_array().expect("results array");

        assert!(
            !results.is_empty(),
            "seeded index must return at least one result; got: {parsed:?}"
        );
        let score = results[0]["score"].as_f64().expect("score field");
        assert!(
            score > 0.0,
            "top result must have positive score; got {score}"
        );
    }

    /// Built the way `run_mcp_server` builds it, the in-process server pins
    /// the index its coordinator writes to. An idle pass over the session's
    /// lazy map, as after 30 quiet minutes, must not take that index away:
    /// an append made after it is still found by `search_nodes`.
    #[cfg(unix)]
    #[tokio::test]
    async fn idle_eviction_keeps_the_index_the_coordinator_writes_to() {
        use crate::server::tantivy_handle::IndexerMsg;
        use crate::server::ProjectRuntime;
        use rmcp::handler::server::wrapper::Parameters;
        use tokio::sync::oneshot;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let runtime = ProjectRuntime::open(&root, WriterKind::Mcp).expect("open project runtime");
        let server = MemoryMcpServer::with_coordinator_and_index(
            root,
            runtime.supervisor(),
            Arc::clone(runtime.index()),
        );

        server
            .index_map
            .lock()
            .expect("index map lock")
            .evict_idle_after(std::time::Duration::ZERO);

        server
            .append_node(Parameters(AppendNodeParams {
                x_source: None,
                content: "quokka survives the idle pass".to_string(),
                source_harness: "test-harness".to_string(),
                skill_action: "rust::mcp".to_string(),
                pain: Some(6.0),
                importance: Some(7.0),
                client_dedup_key: None,
                trust_cap: None,
                content_origin: None,
            }))
            .await
            .expect("append_node ok");
        // The coordinator awaited its indexer send before replying, so this
        // flush on the pinned handle commits the append.
        let (ack_tx, ack_rx) = oneshot::channel();
        runtime
            .index()
            .sender()
            .send(IndexerMsg::Flush { ack: ack_tx })
            .await
            .expect("send flush");
        ack_rx.await.expect("flush ack").expect("flush ok");
        runtime.index().reader().reload().expect("reload reader");

        let result = server
            .search_nodes(Parameters(SearchNodesParams {
                query: "quokka".to_string(),
                k: Some(5),
                min_trust: None,
                mode: None,
            }))
            .await
            .expect("search_nodes ok");
        let text = result
            .content
            .iter()
            .find_map(|c| c.as_text().map(|t| t.text.clone()))
            .expect("text content present");
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        let results = parsed["results"].as_array().expect("results array");
        assert!(
            results.iter().any(|r| r["content"]
                .as_str()
                .unwrap_or("")
                .contains("quokka survives")),
            "the append must be found after the idle pass; got: {parsed:?}"
        );

        drop(server);
        runtime.shutdown().await;
    }

    /// DMD-11: `append_node` stores a valid `x_source`, `search_nodes`
    /// reports the hit CITED with its pointer, and a malformed pointer is
    /// `-32602` with nothing written.
    #[cfg(unix)]
    #[tokio::test]
    async fn append_node_with_a_code_pointer_recalls_as_cited() {
        use crate::server::tantivy_handle::IndexerMsg;
        use crate::server::ProjectRuntime;
        use rmcp::handler::server::wrapper::Parameters;
        use tokio::sync::oneshot;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let (commit, sha) = crate::sources::commit_server_rs(dir.path());
        let runtime = ProjectRuntime::open(&root, WriterKind::Mcp).expect("open project runtime");
        let server = MemoryMcpServer::with_coordinator_and_index(
            root,
            runtime.supervisor(),
            Arc::clone(runtime.index()),
        );
        let pointer = serde_json::json!({
            "kind": "code", "commit": commit, "path": "src/server.rs",
            "lines": "4-5", "sha256": sha,
        });
        let params = |content: &str, x_source: Option<serde_json::Value>| AppendNodeParams {
            x_source,
            content: content.to_string(),
            source_harness: "test-harness".to_string(),
            skill_action: "rust::mcp".to_string(),
            pain: Some(6.0),
            importance: Some(7.0),
            client_dedup_key: None,
            trust_cap: None,
            content_origin: None,
        };

        let err = server
            .append_node(Parameters(params(
                "upsilon bad pointer",
                Some(serde_json::json!({"kind": "code", "commit": "abc"})),
            )))
            .await
            .expect_err("a malformed pointer is refused");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS, "{err:?}");
        assert_eq!(err.message, crate::ingress::SOURCE_SHAPE_MESSAGE, "{err:?}");

        // The pointer counts toward the 4 KiB line cap: a body that fits
        // alone is refused with the existing message once it carries one.
        let long = "w".repeat(3_750);
        let err = server
            .append_node(Parameters(params(&long, Some(pointer.clone()))))
            .await
            .expect_err("over the cap with the pointer");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS, "{err:?}");
        assert_eq!(
            err.message,
            crate::memory_store::learning_too_large_message(),
            "{err:?}"
        );
        server
            .append_node(Parameters(params(&long, None)))
            .await
            .expect("the same body without a pointer fits");

        server
            .append_node(Parameters(params("upsilon port", Some(pointer.clone()))))
            .await
            .expect("append_node ok");
        let (ack_tx, ack_rx) = oneshot::channel();
        runtime
            .index()
            .sender()
            .send(IndexerMsg::Flush { ack: ack_tx })
            .await
            .expect("send flush");
        ack_rx.await.expect("flush ack").expect("flush ok");
        runtime.index().reader().reload().expect("reload reader");

        let result = server
            .search_nodes(Parameters(SearchNodesParams {
                query: "upsilon".to_string(),
                k: Some(5),
                min_trust: None,
                mode: None,
            }))
            .await
            .expect("search_nodes ok");
        let text = result
            .content
            .iter()
            .find_map(|c| c.as_text().map(|t| t.text.clone()))
            .expect("text content present");
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        let results = parsed["results"].as_array().expect("results array");
        assert_eq!(results.len(), 1, "{parsed}");
        assert_eq!(results[0]["tier"], "CITED", "{parsed}");
        assert_eq!(results[0]["x_source"], pointer, "{parsed}");

        drop(server);
        runtime.shutdown().await;
    }

    /// DMD-254: `search_nodes` recalls as the registered client the server
    /// signs as, so `trust.relayed` reads false for its own observations and
    /// true for another client's. With no client it is always false.
    #[cfg(unix)]
    #[tokio::test]
    async fn search_nodes_marks_hits_relayed_for_the_signing_client() {
        use crate::server::tantivy_handle::IndexerMsg;
        use crate::server::ProjectRuntime;
        use rmcp::handler::server::wrapper::Parameters;
        use tokio::sync::oneshot;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let claude = crate::clients::register(&root, "claude-code", 0).unwrap();
        crate::clients::register(&root, "cursor", 0).unwrap();
        let runtime = ProjectRuntime::open(&root, WriterKind::Mcp).expect("open project runtime");
        let server = |client: Option<&str>| {
            MemoryMcpServer::with_coordinator_and_index(
                root.clone(),
                runtime.supervisor(),
                Arc::clone(runtime.index()),
            )
            .with_client_signer(
                client.map(|c| Arc::new(crate::clients::ClientSigner::new(root.clone(), c))),
            )
        };
        server(Some("claude-code"))
            .append_node(Parameters(AppendNodeParams {
                x_source: None,
                content: "wombat relays its burrow plan".to_string(),
                source_harness: "claude-code".to_string(),
                skill_action: "rust::mcp".to_string(),
                pain: Some(6.0),
                importance: Some(7.0),
                client_dedup_key: None,
                trust_cap: None,
                content_origin: None,
            }))
            .await
            .expect("append_node ok");
        let (ack_tx, ack_rx) = oneshot::channel();
        runtime
            .index()
            .sender()
            .send(IndexerMsg::Flush { ack: ack_tx })
            .await
            .expect("send flush");
        ack_rx.await.expect("flush ack").expect("flush ok");
        runtime.index().reader().reload().expect("reload reader");

        for (client, relayed) in [
            (Some("claude-code"), false),
            (Some("cursor"), true),
            (Some("nobody"), false),
            (None, false),
        ] {
            let result = server(client)
                .search_nodes(Parameters(SearchNodesParams {
                    query: "wombat".to_string(),
                    k: Some(5),
                    min_trust: None,
                    mode: None,
                }))
                .await
                .expect("search_nodes ok");
            let text = result
                .content
                .iter()
                .find_map(|c| c.as_text().map(|t| t.text.clone()))
                .expect("text content present");
            let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid json");
            let hit = &parsed["results"][0];
            assert_eq!(
                hit["trust"]["observers"],
                serde_json::json!([claude.client_id]),
                "{parsed}"
            );
            assert_eq!(hit["trust"]["depth"], 0, "{parsed}");
            assert_eq!(
                hit["trust"]["relayed"], relayed,
                "client={client:?}: {parsed}"
            );
            assert!(parsed.get("withheld").is_none(), "review off: {parsed}");
        }

        // DMD-130: `min_trust` keeps the hit at its own label and leaves
        // it out above it; an unknown name is -32602.
        for (min, hits, count) in [("registered_client", 1, 0), ("daemon", 0, 1)] {
            let result = server(None)
                .search_nodes(Parameters(SearchNodesParams {
                    query: "wombat".to_string(),
                    k: Some(5),
                    min_trust: Some(min.to_string()),
                    mode: None,
                }))
                .await
                .expect("search_nodes ok");
            let text = result
                .content
                .iter()
                .find_map(|c| c.as_text().map(|t| t.text.clone()))
                .expect("text content present");
            let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid json");
            assert_eq!(
                parsed["results"].as_array().unwrap().len(),
                hits,
                "min_trust={min}: {parsed}"
            );
            assert_eq!(
                parsed["filtered"],
                serde_json::json!({"count": count, "reason": "below_min_trust", "min_trust": min}),
                "{parsed}"
            );
        }
        let err = server(None)
            .search_nodes(Parameters(SearchNodesParams {
                query: "wombat".to_string(),
                k: Some(5),
                min_trust: Some("trusted".to_string()),
                mode: None,
            }))
            .await
            .expect_err("unknown label refused");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS, "{err:?}");
        assert!(err.message.contains("unknown label \"trusted\""), "{err:?}");

        // DMD-10: mode=exact reads the decay archive and marks its hits; an
        // unknown mode is refused like an unknown label.
        std::fs::create_dir_all(root.snapshots_dir()).unwrap();
        let mut archived: AgentLearning = serde_json::from_value(serde_json::json!({
            "schema_version": "1.0.0",
            "id": "evt_01ARZ3NDEKTSV4RRFFQ69G5FAW",
            "timestamp": "2020-01-01T00:00:00Z",
            "pain": 5.0,
            "importance": 5.0,
            "pinned": false,
            "skill_action": "rust::mcp",
            "source_harness": "claude-code",
            "content": "x"
        }))
        .unwrap();
        archived.content = "wombat archived burrow".to_string();
        std::fs::write(
            root.snapshot_file("2020-04-01"),
            format!("{}\n", serde_json::to_string(&archived).unwrap()),
        )
        .unwrap();
        for (mode, want) in [(None, false), (Some("exact"), true)] {
            let result = server(None)
                .search_nodes(Parameters(SearchNodesParams {
                    query: "wombat".to_string(),
                    k: Some(5),
                    min_trust: None,
                    mode: mode.map(str::to_string),
                }))
                .await
                .expect("search_nodes ok");
            let text = result
                .content
                .iter()
                .find_map(|c| c.as_text().map(|t| t.text.clone()))
                .expect("text");
            let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
            let found = parsed["results"]
                .as_array()
                .unwrap()
                .iter()
                .any(|h| h["id"] == "evt_01ARZ3NDEKTSV4RRFFQ69G5FAW" && h["archived"] == true);
            assert_eq!(found, want, "mode={mode:?}: {parsed}");
        }
        let err = server(None)
            .search_nodes(Parameters(SearchNodesParams {
                query: "wombat".to_string(),
                k: Some(5),
                min_trust: None,
                mode: Some("fuzzy".to_string()),
            }))
            .await
            .expect_err("unknown mode refused");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS, "{err:?}");

        // DMD-129: with the review on, search_nodes says how many lessons
        // are held for review.
        std::fs::write(
            root.dreamd_dir().join("config.toml"),
            "[trust]\nreview = \"on\"\n",
        )
        .unwrap();
        let result = server(None)
            .search_nodes(Parameters(SearchNodesParams {
                query: "wombat".to_string(),
                k: Some(5),
                min_trust: None,
                mode: None,
            }))
            .await
            .expect("search_nodes ok");
        let text = result
            .content
            .iter()
            .find_map(|c| c.as_text().map(|t| t.text.clone()))
            .expect("text content present");
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert_eq!(
            parsed["withheld"],
            serde_json::json!({"count": 0, "reason": "held_for_review"}),
            "{parsed}"
        );
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn append_node_no_coordinator_returns_error() {
        use rmcp::handler::server::wrapper::Parameters;

        let server = MemoryMcpServer::new();
        let result = server
            .append_node(Parameters(AppendNodeParams {
                x_source: None,
                content: "test content".to_string(),
                source_harness: "test".to_string(),
                skill_action: "rust.test".to_string(),
                pain: None,
                importance: None,
                client_dedup_key: None,
                trust_cap: None,
                content_origin: None,
            }))
            .await;

        assert!(
            result.is_err(),
            "append_node with no coordinator must return an error"
        );
    }

    /// DMD-253: an in-process server started as a registered client signs
    /// every append, and the writer labels it `registered_client`. The tool
    /// call itself cannot carry a client proof.
    #[cfg(unix)]
    #[tokio::test]
    async fn append_node_signed_as_a_registered_client_reads_registered_client() {
        use crate::server::{Supervisor, COORDINATOR_CHANNEL_CAPACITY};
        use rmcp::handler::server::wrapper::Parameters;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        crate::clients::register(&root, "claude-code", 0).unwrap();
        let lock = writer_lock(&root);
        let supervisor = Supervisor::start(&root, &lock, COORDINATOR_CHANNEL_CAPACITY, None)
            .expect("start supervisor");
        let signer = Arc::new(crate::clients::ClientSigner::new(
            root.clone(),
            "claude-code",
        ));
        let signed = MemoryMcpServer::with_coordinator(root.clone(), supervisor.sender())
            .with_client_signer(Some(signer));
        let unsigned = MemoryMcpServer::with_coordinator(root.clone(), supervisor.sender());
        let params = |harness: &str| AppendNodeParams {
            x_source: None,
            content: "test content".to_string(),
            source_harness: harness.to_string(),
            skill_action: "rust::test".to_string(),
            pain: None,
            importance: None,
            client_dedup_key: None,
            trust_cap: None,
            content_origin: None,
        };
        signed
            .append_node(Parameters(params("claude-code")))
            .await
            .unwrap();
        signed
            .append_node(Parameters(params("cursor")))
            .await
            .unwrap();
        unsigned
            .append_node(Parameters(params("claude-code")))
            .await
            .unwrap();

        let lines = crate::labels::read_label_lines(&root.provenance_labels()).unwrap();
        let got: Vec<(&str, Option<bool>)> = lines
            .iter()
            .map(|l| (l.label.as_str(), l.harness_mismatch))
            .collect();
        assert_eq!(
            got,
            vec![
                ("registered_client", Some(false)),
                ("registered_client", Some(true)),
                ("local_unverified", None),
            ]
        );
        drop(supervisor);
        drop(lock);
    }

    /// Signed appends sent in parallel, as a harness sends parallel tool
    /// calls, all read `registered_client`: none is written after a later
    /// counter and read as `replayed`. Before the fix, one of three parallel
    /// appends over `dreamd mcp --client` read `local_unverified`.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_signed_appends_all_read_registered_client() {
        use crate::server::{Supervisor, COORDINATOR_CHANNEL_CAPACITY};
        use rmcp::handler::server::wrapper::Parameters;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        crate::clients::register(&root, "claude-code", 0).unwrap();
        let lock = writer_lock(&root);
        let supervisor = Supervisor::start(&root, &lock, COORDINATOR_CHANNEL_CAPACITY, None)
            .expect("start supervisor");
        let signer = Arc::new(crate::clients::ClientSigner::new(
            root.clone(),
            "claude-code",
        ));
        let server = MemoryMcpServer::with_coordinator(root.clone(), supervisor.sender())
            .with_client_signer(Some(signer));
        let mut tasks = Vec::new();
        for i in 0..12 {
            let server = server.clone();
            tasks.push(tokio::spawn(async move {
                server
                    .append_node(Parameters(AppendNodeParams {
                        x_source: None,
                        content: format!("parallel signed append {i}"),
                        source_harness: "claude-code".to_string(),
                        skill_action: "rust::test".to_string(),
                        pain: None,
                        importance: None,
                        client_dedup_key: None,
                        trust_cap: None,
                        content_origin: None,
                    }))
                    .await
                    .unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let lines = crate::labels::read_label_lines(&root.provenance_labels()).unwrap();
        assert_eq!(lines.len(), 12);
        for line in &lines {
            assert_eq!(line.label, "registered_client", "{line:?}");
        }
        drop(supervisor);
        drop(lock);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn append_node_with_coordinator_returns_outcome() {
        use crate::server::{Supervisor, COORDINATOR_CHANNEL_CAPACITY};
        use rmcp::handler::server::wrapper::Parameters;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let jsonl_path = root.episodic_jsonl();

        let lock = writer_lock(&root);
        let supervisor = Supervisor::start(&root, &lock, COORDINATOR_CHANNEL_CAPACITY, None)
            .expect("start supervisor");
        let tx = supervisor.sender();
        let server = MemoryMcpServer::with_coordinator(root, tx);

        let result = server
            .append_node(Parameters(AppendNodeParams {
                x_source: None,
                content: "test content".to_string(),
                source_harness: "test-harness".to_string(),
                skill_action: "rust::test".to_string(),
                pain: Some(6.0),
                importance: Some(7.0),
                client_dedup_key: None,
                trust_cap: None,
                content_origin: None,
            }))
            .await
            .expect("append_node ok");

        let text = result
            .content
            .iter()
            .find_map(|c| c.as_text().map(|t| t.text.as_str()))
            .expect("text content present");

        let parsed: serde_json::Value = serde_json::from_str(text).expect("valid json");
        assert!(
            parsed["id"].as_str().unwrap_or("").starts_with("evt_"),
            "id must be daemon-minted; got: {parsed:?}"
        );
        let resp_ts = parsed["timestamp"]
            .as_str()
            .expect("timestamp must be present");
        assert_eq!(
            parsed["deduplicated"],
            serde_json::json!(false),
            "first append must not be deduplicated"
        );

        let jsonl = std::fs::read_to_string(jsonl_path).expect("read jsonl");
        let record: AgentLearning =
            serde_json::from_str(jsonl.lines().next().expect("one line")).expect("parse record");
        assert_eq!(
            record.timestamp.to_rfc3339(),
            resp_ts,
            "in-process response timestamp must match on-disk daemon stamp"
        );
    }

    /// In-process `append_node` must redact secrets before persist (via
    /// [`LearnIngress`] — same rules as HTTP `post_learn`).
    #[cfg(unix)]
    #[tokio::test]
    async fn append_node_content_redacted() {
        use crate::server::{Supervisor, COORDINATOR_CHANNEL_CAPACITY};
        use rmcp::handler::server::wrapper::Parameters;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let lock = writer_lock(&root);
        let supervisor = Supervisor::start(&root, &lock, COORDINATOR_CHANNEL_CAPACITY, None)
            .expect("start supervisor");
        let server = MemoryMcpServer::with_coordinator(root.clone(), supervisor.sender());

        let secret = "AKIAIOSFODNN7EXAMPLE";
        server
            .append_node(Parameters(AppendNodeParams {
                x_source: None,
                content: format!("key is {secret}"),
                source_harness: "test-harness".to_string(),
                skill_action: "rust::test".to_string(),
                pain: None,
                importance: None,
                client_dedup_key: None,
                trust_cap: None,
                content_origin: None,
            }))
            .await
            .expect("append_node ok");

        let jsonl = std::fs::read_to_string(root.episodic_jsonl()).expect("read jsonl");
        let record: serde_json::Value =
            serde_json::from_str(jsonl.lines().next().expect("one line")).expect("parse record");
        assert!(
            !record["content"].as_str().unwrap().contains(secret),
            "secret must not appear on disk after redaction"
        );
        assert!(
            record["content"].as_str().unwrap().contains("[REDACTED]"),
            "REDACTED marker must be present"
        );
    }

    /// WEG-275: the in-process store's ingress rejects a dotted/slashed
    /// `skill_action` (`[a-z0-9_]` segments only) and an out-of-range score via
    /// `invalid_params` — both validated before the coordinator is touched.
    /// BZR-1301 test 13: the code is `-32602` and the text is the daemon's.
    #[cfg(unix)]
    #[tokio::test]
    async fn append_node_rejects_invalid_skill_action_and_score() {
        use crate::server::{Supervisor, COORDINATOR_CHANNEL_CAPACITY};
        use rmcp::handler::server::wrapper::Parameters;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let lock = writer_lock(&root);
        let supervisor = Supervisor::start(&root, &lock, COORDINATOR_CHANNEL_CAPACITY, None)
            .expect("start supervisor");
        let server = MemoryMcpServer::with_coordinator(root, supervisor.sender());

        // Dotted skill_action — rejected by the tightened charset.
        let dotted = server
            .append_node(Parameters(AppendNodeParams {
                x_source: None,
                content: "c".to_string(),
                source_harness: "test".to_string(),
                skill_action: "BAD::UPPER.dots".to_string(),
                pain: None,
                importance: None,
                client_dedup_key: None,
                trust_cap: None,
                content_origin: None,
            }))
            .await
            .expect_err("dotted skill_action must be rejected");
        assert_eq!(dotted.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(
            dotted.message,
            "invalid skill_action: segment contains characters outside [a-z0-9_]"
        );

        // Out-of-range pain — rejected before the unwrap_or default.
        let bad_pain = server
            .append_node(Parameters(AppendNodeParams {
                x_source: None,
                content: "c".to_string(),
                source_harness: "test".to_string(),
                skill_action: "rust::tokio".to_string(),
                pain: Some(1e9),
                importance: None,
                client_dedup_key: None,
                trust_cap: None,
                content_origin: None,
            }))
            .await
            .expect_err("out-of-range pain must be rejected");
        assert_eq!(bad_pain.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(bad_pain.message, "pain must be in 0.0..=10.0");
    }

    /// BZR-1301 test 14: an in-process learning over the line cap is the
    /// caller's to fix (`-32602`), with the daemon client's 413 message.
    #[cfg(unix)]
    #[tokio::test]
    async fn append_node_oversize_content_is_invalid_params_in_process() {
        use crate::server::{Supervisor, COORDINATOR_CHANNEL_CAPACITY};
        use rmcp::handler::server::wrapper::Parameters;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let lock = writer_lock(&root);
        let supervisor = Supervisor::start(&root, &lock, COORDINATOR_CHANNEL_CAPACITY, None)
            .expect("start supervisor");
        let server = MemoryMcpServer::with_coordinator(root.clone(), supervisor.sender());

        let err = server
            .append_node(Parameters(AppendNodeParams {
                x_source: None,
                content: "x".repeat(5 * 1024),
                source_harness: "test".to_string(),
                skill_action: "rust::tokio".to_string(),
                pain: None,
                importance: None,
                client_dedup_key: None,
                trust_cap: None,
                content_origin: None,
            }))
            .await
            .expect_err("a learning over the line cap must be rejected");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(
            err.message,
            crate::memory_store::learning_too_large_message()
        );
        let log = std::fs::read_to_string(root.episodic_jsonl()).unwrap_or_default();
        assert_eq!(log.lines().filter(|l| !l.trim().is_empty()).count(), 0);
    }

    /// BZR-1301 test 12: one JSON-RPC code per store error kind, as it goes
    /// on the wire.
    #[test]
    fn memory_store_error_kinds_map_to_their_json_rpc_codes() {
        for (err, code) in [
            (MemoryStoreError::InvalidParams("x".to_string()), -32602),
            (MemoryStoreError::InvalidRequest("x".to_string()), -32600),
            (MemoryStoreError::Internal("x".to_string()), -32603),
        ] {
            let mcp = McpError::from(err);
            let wire = serde_json::to_value(&mcp).expect("serialize error");
            assert_eq!(wire["code"], code);
            assert_eq!(wire["message"], "x");
        }
    }

    /// BZR-1301 test 23 (D2): in-process `search_nodes` applies the same
    /// query limit as the daemon.
    #[cfg(unix)]
    #[tokio::test]
    async fn search_nodes_in_process_refuses_a_query_over_the_limit() {
        use crate::ingress::{query_too_long_message, MAX_RECALL_QUERY_BYTES};
        use rmcp::handler::server::wrapper::Parameters;

        let dir = tempfile::tempdir().expect("tempdir");
        let server = MemoryMcpServer::with_agent_root(setup_agent_root(dir.path()));

        let err = server
            .search_nodes(Parameters(SearchNodesParams {
                query: "word ".repeat(20_480),
                k: Some(3),
                min_trust: None,
                mode: None,
            }))
            .await
            .expect_err("a query over the limit must be refused");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(err.message, query_too_long_message());

        server
            .search_nodes(Parameters(SearchNodesParams {
                query: "a".repeat(MAX_RECALL_QUERY_BYTES),
                k: Some(3),
                min_trust: None,
                mode: None,
            }))
            .await
            .expect("a query at the limit is searched");
    }

    // ── Daemon store over HTTP-over-UDS (WEG-259) ────────────────────────────

    /// Unit: `build_recall_request` sets GET, the percent-encoded URI, and the
    /// `X-Agent-Root` header. Pure — no socket, no async.
    #[cfg(unix)]
    #[test]
    fn test_build_recall_request_sets_correct_uri_method_and_header() {
        let req = build_recall_request("rust tokio", 5, "/home/u/project").expect("build");
        assert_eq!(req.method(), hyper::Method::GET);
        assert_eq!(
            req.uri().to_string(),
            "/api/v1/recall?q=rust%20tokio&k=5",
            "query must be percent-encoded"
        );
        assert_eq!(
            req.headers()
                .get("x-agent-root")
                .and_then(|v| v.to_str().ok()),
            Some("/home/u/project")
        );
    }

    /// Unit: `build_learn_request` sets POST, `Content-Type: application/json`,
    /// `X-Agent-Root`, and a body that round-trips through `LearnRequest`, the
    /// type the daemon deserializes (DRM-104). The dedup key travels in the
    /// body, not as `X-Client-Dedup-Key` (DRM-106).
    /// `#[tokio::test]` only to collect the in-memory body — there is no
    /// socket.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_build_learn_request_sets_correct_method_content_type_and_header() {
        let params = AppendNodeParams {
            x_source: None,
            content: "body content".to_string(),
            source_harness: "claude-code".to_string(),
            skill_action: "rust::cargo::test".to_string(),
            pain: Some(7.0),
            importance: Some(8.0),
            client_dedup_key: Some("dedup-1".to_string()),
            trust_cap: None,
            content_origin: None,
        };
        let req = build_learn_request(&params.into(), "/home/u/project").expect("build");

        assert_eq!(req.method(), hyper::Method::POST);
        assert_eq!(req.uri().to_string(), "/api/v1/learn");
        assert_eq!(
            req.headers()
                .get(hyper::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(
            req.headers()
                .get("x-agent-root")
                .and_then(|v| v.to_str().ok()),
            Some("/home/u/project")
        );
        assert!(
            req.headers().get("x-client-dedup-key").is_none(),
            "the key is not sent as a header"
        );

        let body = req.into_body().collect().await.expect("collect").to_bytes();
        let parsed: crate::ingress::LearnRequest =
            serde_json::from_slice(&body).expect("body round-trips as LearnRequest");
        assert_eq!(parsed.client_dedup_key, Some("dedup-1".to_string()));
        assert_eq!(parsed.skill_action, "rust::cargo::test");
        assert_eq!(parsed.source_harness, "claude-code");
        assert_eq!(parsed.content, "body content");
        assert_eq!(parsed.pain, 7.0);
        assert_eq!(parsed.importance, 8.0);
    }

    /// Spawn an in-process daemon over UDS for the daemon-store integration tests.
    /// `with_coordinator` controls whether append writes are durable (real
    /// coordinator) or whether only read paths are exercised.
    #[cfg(unix)]
    async fn spawn_test_daemon(
        agent_root: &AgentRoot,
        registry_path: std::path::PathBuf,
        sock_path: &std::path::Path,
        with_coordinator: bool,
    ) {
        use crate::server::uds_server::{bind_api_socket, serve_uds};
        use crate::server::{build_router, AppState, Supervisor, COORDINATOR_CHANNEL_CAPACITY};

        let supervisor = if with_coordinator {
            let lock = writer_lock(agent_root);
            Supervisor::start(agent_root, &lock, COORDINATOR_CHANNEL_CAPACITY, None)
                .expect("start supervisor")
        } else {
            Supervisor::for_backpressure_test().0
        };
        let state = AppState::new(
            registry_path,
            supervisor,
            nix::unistd::Uid::current().as_raw(),
        );
        let router = build_router(state);
        let listener = bind_api_socket(sock_path).expect("bind api socket");
        tokio::spawn(async move {
            serve_uds(listener, router).await.ok();
        });
        // Let the accept loop start before the first client connect.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    /// Write a single-project registry pointing at `canonical_root`.
    #[cfg(unix)]
    fn write_registry(registry_path: &std::path::Path, canonical_root: &str) {
        std::fs::write(
            registry_path,
            format!("[[projects]]\nroot = \"{canonical_root}\"\n"),
        )
        .expect("write registry");
    }

    /// Integration: search_nodes over the daemon store returns daemon results.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_remote_search_nodes_round_trips_via_uds() {
        use crate::server::tantivy_handle::{
            IndexerMsg, TantivyIndexHandle, DEFAULT_COMMIT_CADENCE,
        };
        use chrono::{DateTime, Utc};
        use tokio::sync::oneshot;

        let dir = tempfile::tempdir().expect("tempdir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let root = setup_agent_root(&canonical);

        // Seed one learning into the on-disk Tantivy index, then release the
        // writer so the daemon can open its own handle.
        {
            let lock = writer_lock(&root);
            let handle =
                TantivyIndexHandle::open(&root, &lock, DEFAULT_COMMIT_CADENCE).expect("open");
            let tx = handle.sender();
            let id = EventId::parse("evt_01ARZ3NDEKTSV4RRFFQ69G5FA0").expect("id");
            let learning = AgentLearning {
                x_source: None,
                schema_version: "1.0.0".to_string(),
                id: id.clone(),
                timestamp: DateTime::parse_from_rfc3339("2026-05-22T10:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
                pain: 7.0,
                importance: 8.0,
                pinned: false,
                skill_action: "rust.tokio".to_string(),
                source_harness: "test-harness".to_string(),
                content: "rust async tokio channel".to_string(),
            };
            append_to_log(&root, &learning);
            tx.send(IndexerMsg::Append {
                event_id: id,
                learning,
            })
            .await
            .expect("append");
            let (ack_tx, ack_rx) = oneshot::channel();
            tx.send(IndexerMsg::Flush { ack: ack_tx })
                .await
                .expect("flush send");
            ack_rx.await.expect("flush ack").expect("flush ok");
            drop(tx);
            handle.shutdown().await.expect("shutdown");
        }

        let canonical_str = canonical.to_string_lossy().into_owned();
        let registry_path = canonical.join("registry.toml");
        let sock_path = canonical.join("daemon.sock");
        write_registry(&registry_path, &canonical_str);
        spawn_test_daemon(&root, registry_path, &sock_path, false).await;

        let server = MemoryMcpServer::with_remote(sock_path, canonical_str);
        let result = server
            .search_nodes(Parameters(SearchNodesParams {
                query: "rust tokio async".to_string(),
                k: Some(5),
                min_trust: None,
                mode: None,
            }))
            .await
            .expect("search_nodes ok");

        let text = result
            .content
            .iter()
            .find_map(|c| c.as_text().map(|t| t.text.clone()))
            .expect("text content present");
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        let results = parsed["results"].as_array().expect("results array");
        assert!(
            !results.is_empty(),
            "remote search must return results; got: {parsed:?}"
        );
        assert!(
            results[0]["content"]
                .as_str()
                .unwrap_or("")
                .contains("tokio"),
            "top result content must match seeded learning; got: {parsed:?}"
        );
    }

    /// Integration: append_node over the daemon store writes durably and the
    /// daemon mints the EventId.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_remote_append_node_round_trips_via_uds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let root = setup_agent_root(&canonical);

        let canonical_str = canonical.to_string_lossy().into_owned();
        let registry_path = canonical.join("registry.toml");
        let sock_path = canonical.join("daemon.sock");
        write_registry(&registry_path, &canonical_str);
        spawn_test_daemon(&root, registry_path, &sock_path, true).await;

        let server = MemoryMcpServer::with_remote(sock_path, canonical_str);
        let result = server
            .append_node(Parameters(AppendNodeParams {
                x_source: None,
                content: "remote append content".to_string(),
                source_harness: "test-harness".to_string(),
                skill_action: "rust::remote".to_string(),
                pain: Some(6.0),
                importance: Some(7.0),
                client_dedup_key: None,
                trust_cap: None,
                content_origin: None,
            }))
            .await
            .expect("append_node ok");

        let text = result
            .content
            .iter()
            .find_map(|c| c.as_text().map(|t| t.text.clone()))
            .expect("text content present");
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert!(
            parsed["id"].as_str().unwrap_or("").starts_with("evt_"),
            "id must be daemon-minted; got: {parsed:?}"
        );
        let resp_ts = parsed["timestamp"]
            .as_str()
            .expect("timestamp must be present");
        assert_eq!(
            parsed["deduplicated"],
            serde_json::json!(false),
            "first append must not be deduplicated"
        );

        // The learning must be durably on disk in the episodic JSONL.
        let jsonl = std::fs::read_to_string(root.episodic_jsonl()).expect("read jsonl");
        let lines: Vec<&str> = jsonl.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(
            lines.len(),
            1,
            "exactly one learning persisted; got: {jsonl:?}"
        );
        let record: AgentLearning = serde_json::from_str(lines[0]).expect("record is valid json");
        assert_eq!(record.content, "remote append content");
        assert_eq!(record.skill_action, "rust::remote");
        assert_eq!(
            record.timestamp.to_rfc3339(),
            resp_ts,
            "daemon-store response timestamp must match on-disk daemon stamp"
        );
    }

    /// Integration: the daemon store forwards a dotted `skill_action` to the daemon;
    /// daemon validation must reject it and nothing is persisted. BZR-1301
    /// test 15: the caller gets the daemon's own text, the same as in-process,
    /// as `-32602`.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_remote_append_rejects_invalid_skill_action_via_daemon() {
        use rmcp::handler::server::wrapper::Parameters;

        let dir = tempfile::tempdir().expect("tempdir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let root = setup_agent_root(&canonical);

        let canonical_str = canonical.to_string_lossy().into_owned();
        let registry_path = canonical.join("registry.toml");
        let sock_path = canonical.join("daemon.sock");
        write_registry(&registry_path, &canonical_str);
        spawn_test_daemon(&root, registry_path, &sock_path, true).await;

        let server = MemoryMcpServer::with_remote(sock_path, canonical_str);
        let err = server
            .append_node(Parameters(AppendNodeParams {
                x_source: None,
                content: "must not land".to_string(),
                source_harness: "test-harness".to_string(),
                skill_action: "BAD::UPPER.dots".to_string(),
                pain: None,
                importance: None,
                client_dedup_key: None,
                trust_cap: None,
                content_origin: None,
            }))
            .await
            .expect_err("dotted skill_action must be rejected by daemon");

        assert_eq!(
            err.code,
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "daemon 400 must map to invalid_params; got: {err:?}"
        );
        assert_eq!(
            serde_json::to_value(&err).expect("serialize")["code"],
            -32602
        );
        let in_process = crate::ingress::LearnIngress::validate_skill_action("BAD::UPPER.dots")
            .expect_err("invalid")
            .to_string();
        assert_eq!(err.message, in_process);
        assert_eq!(
            err.message,
            "invalid skill_action: segment contains characters outside [a-z0-9_]"
        );
        assert!(!err.message.contains("X-Agent-Root"));

        let content = std::fs::read_to_string(root.episodic_jsonl()).unwrap_or_default();
        let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(
            lines.len(),
            0,
            "rejected append must not persist; got: {content:?}"
        );
    }

    /// Integration: `1e40` goes over the wire as an `f64`, and the daemon's
    /// one ingress call refuses it with the same message as in-process
    /// (DRM-104; BZR-1301 test 16). Nothing is persisted.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_remote_append_rejects_out_of_range_pain_via_daemon() {
        use rmcp::handler::server::wrapper::Parameters;

        let dir = tempfile::tempdir().expect("tempdir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let root = setup_agent_root(&canonical);

        let canonical_str = canonical.to_string_lossy().into_owned();
        let registry_path = canonical.join("registry.toml");
        let sock_path = canonical.join("daemon.sock");
        write_registry(&registry_path, &canonical_str);
        spawn_test_daemon(&root, registry_path, &sock_path, true).await;

        let server = MemoryMcpServer::with_remote(sock_path, canonical_str);
        for pain in [1e9, 1e40] {
            let err = server
                .append_node(Parameters(AppendNodeParams {
                    x_source: None,
                    content: "must not land".to_string(),
                    source_harness: "test-harness".to_string(),
                    skill_action: "rust::tokio".to_string(),
                    pain: Some(pain),
                    importance: None,
                    client_dedup_key: None,
                    trust_cap: None,
                    content_origin: None,
                }))
                .await
                .expect_err("out-of-range pain must be rejected");

            assert_eq!(
                err.code,
                rmcp::model::ErrorCode::INVALID_PARAMS,
                "pain {pain} must map to invalid_params; got: {err:?}"
            );
            assert_eq!(err.message, "pain must be in 0.0..=10.0");
        }

        let content = std::fs::read_to_string(root.episodic_jsonl()).unwrap_or_default();
        let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(
            lines.len(),
            0,
            "rejected append must not persist; got: {content:?}"
        );
    }

    /// Integration: the daemon store sends raw, un-redacted content to the
    /// daemon (`build_learn_request` skips redaction on purpose); the daemon
    /// **must** redo the redaction the in-process path performs, so the secret
    /// never reaches disk. This is the redaction half of "the daemon redoes
    /// what `build_learn_request` skips"; `skill_action` is the sibling
    /// rejection test above.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_remote_append_redacts_content_via_daemon() {
        use rmcp::handler::server::wrapper::Parameters;

        let dir = tempfile::tempdir().expect("tempdir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let root = setup_agent_root(&canonical);

        let canonical_str = canonical.to_string_lossy().into_owned();
        let registry_path = canonical.join("registry.toml");
        let sock_path = canonical.join("daemon.sock");
        write_registry(&registry_path, &canonical_str);
        spawn_test_daemon(&root, registry_path, &sock_path, true).await;

        let secret = "AKIAIOSFODNN7EXAMPLE";
        let server = MemoryMcpServer::with_remote(sock_path, canonical_str);
        server
            .append_node(Parameters(AppendNodeParams {
                x_source: None,
                content: format!("key is {secret}"),
                source_harness: "test-harness".to_string(),
                skill_action: "rust::remote".to_string(),
                pain: None,
                importance: None,
                client_dedup_key: None,
                trust_cap: None,
                content_origin: None,
            }))
            .await
            .expect("append_node ok (redaction transforms, never rejects)");

        let jsonl = std::fs::read_to_string(root.episodic_jsonl()).expect("read jsonl");
        let record: serde_json::Value =
            serde_json::from_str(jsonl.lines().next().expect("one line")).expect("parse record");
        assert!(
            !record["content"].as_str().unwrap().contains(secret),
            "daemon must redact the secret build_learn_request forwarded raw; got: {record:?}"
        );
        assert!(
            record["content"].as_str().unwrap().contains("[REDACTED]"),
            "REDACTED marker must be present after the daemon re-does redaction"
        );
    }

    /// Integration: an unregistered agent root yields a 404 from the daemon,
    /// which the daemon store surfaces as `invalid_request` (not a dropped
    /// connection).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_remote_unregistered_root_returns_invalid_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let root = setup_agent_root(&canonical);

        // registry.toml is never written → the registry lookup returns Ok(None) → 404.
        let registry_path = canonical.join("registry.toml");
        let sock_path = canonical.join("daemon.sock");
        spawn_test_daemon(&root, registry_path, &sock_path, false).await;

        let server =
            MemoryMcpServer::with_remote(sock_path, canonical.to_string_lossy().into_owned());
        let err = server
            .search_nodes(Parameters(SearchNodesParams {
                query: "anything".to_string(),
                k: Some(3),
                min_trust: None,
                mode: None,
            }))
            .await
            .expect_err("unregistered root must error");

        assert_eq!(
            err.code,
            rmcp::model::ErrorCode::INVALID_REQUEST,
            "404 must map to invalid_request; got: {err:?}"
        );
        // DRM-107: the message names this store and this process's `init`.
        assert_eq!(
            err.message,
            crate::memory_store::not_registered_message(
                &canonical.to_string_lossy(),
                crate::launcher::Launcher::from_env(),
            )
        );
    }

    /// BZR-1301 test 17: a query over the limit is refused before any
    /// request is built, as `-32602`, never as the `http` crate's
    /// "uri too long". The second server has no daemon behind it, which
    /// shows the check runs before any connect.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_remote_search_nodes_refuses_a_query_over_the_limit() {
        use crate::ingress::query_too_long_message;

        let dir = tempfile::tempdir().expect("tempdir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let root = setup_agent_root(&canonical);
        let canonical_str = canonical.to_string_lossy().into_owned();
        let registry_path = canonical.join("registry.toml");
        let sock_path = canonical.join("daemon.sock");
        write_registry(&registry_path, &canonical_str);
        spawn_test_daemon(&root, registry_path, &sock_path, false).await;

        let live = MemoryMcpServer::with_remote(sock_path, canonical_str.clone());
        let none = MemoryMcpServer::with_remote(canonical.join("no-daemon.sock"), canonical_str);
        for server in [live, none] {
            let err = server
                .search_nodes(Parameters(SearchNodesParams {
                    query: "word ".repeat(20_480),
                    k: Some(3),
                    min_trust: None,
                    mode: None,
                }))
                .await
                .expect_err("a query over the limit must be refused");
            assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert_eq!(
                serde_json::to_value(&err).expect("serialize")["code"],
                -32602
            );
            assert_eq!(err.message, query_too_long_message());
        }
    }

    /// BZR-1301 test 22 (D1) asserted that a query the parser rejected was the
    /// caller's mistake in daemon mode too: the daemon answered 400 and the
    /// caller got `-32602` with the same text the in-process store gave.
    /// DRM-108 changed the expectation: recall takes any text, so the same
    /// query is `Ok` in daemon mode and in process, with the same ids in the
    /// same order.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_remote_search_nodes_takes_a_skill_action_query() {
        let dir = tempfile::tempdir().expect("tempdir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let root = setup_agent_root(&canonical);
        seed_rust_tokio_log(&root);
        let canonical_str = canonical.to_string_lossy().into_owned();
        let registry_path = canonical.join("registry.toml");
        let sock_path = canonical.join("daemon.sock");
        write_registry(&registry_path, &canonical_str);
        spawn_test_daemon(&root, registry_path, &sock_path, false).await;

        let server = MemoryMcpServer::with_remote(sock_path, canonical_str);
        let remote = server
            .search_nodes(Parameters(SearchNodesParams {
                query: "rust::tokio".to_string(),
                k: Some(3),
                min_trust: None,
                mode: None,
            }))
            .await
            .expect("daemon mode takes a skill_action as the query");

        let other = tempfile::tempdir().expect("tempdir");
        let other_root = setup_agent_root(other.path());
        seed_rust_tokio_log(&other_root);
        let local = MemoryMcpServer::with_agent_root(other_root)
            .search_nodes(Parameters(SearchNodesParams {
                query: "rust::tokio".to_string(),
                k: Some(3),
                min_trust: None,
                mode: None,
            }))
            .await
            .expect("in process takes it too");
        let ids = result_ids(&remote);
        assert!(!ids.is_empty(), "the seeded events match rust::tokio");
        assert_eq!(ids, result_ids(&local));
    }

    /// BZR-1301 test 24 (Amendment 1 item 9) asserted that, in process, a
    /// query the parser rejected was `-32602` too, with the text daemon mode
    /// gave for the same query. DRM-108 changed the expectation: both queries
    /// are `Ok` in both modes, with the same ids in the same order.
    #[cfg(unix)]
    #[tokio::test]
    async fn search_nodes_takes_former_parse_errors_in_both_modes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let root = setup_agent_root(&canonical);
        seed_rust_tokio_log(&root);
        let canonical_str = canonical.to_string_lossy().into_owned();
        let registry_path = canonical.join("registry.toml");
        let sock_path = canonical.join("daemon.sock");
        write_registry(&registry_path, &canonical_str);
        spawn_test_daemon(&root, registry_path, &sock_path, false).await;
        let daemon = MemoryMcpServer::with_remote(sock_path, canonical_str);

        let other = tempfile::tempdir().expect("tempdir");
        let other_root = setup_agent_root(other.path());
        seed_rust_tokio_log(&other_root);
        let in_process = MemoryMcpServer::with_agent_root(other_root);

        async fn search(server: &MemoryMcpServer, query: &str) -> Result<CallToolResult, McpError> {
            server
                .search_nodes(Parameters(SearchNodesParams {
                    query: query.to_string(),
                    k: Some(3),
                    min_trust: None,
                    mode: None,
                }))
                .await
        }

        for query in ["\"unbalanced", "rust::tokio"] {
            let local = search(&in_process, query)
                .await
                .unwrap_or_else(|e| panic!("in process takes {query}: {e:?}"));
            let remote = search(&daemon, query)
                .await
                .unwrap_or_else(|e| panic!("daemon mode takes {query}: {e:?}"));
            assert_eq!(result_ids(&remote), result_ids(&local), "{query}");
        }
        let hits = search(&in_process, "rust::tokio").await.expect("search");
        assert!(
            !result_ids(&hits).is_empty(),
            "rust::tokio matches the seeded events"
        );
    }

    /// DRM-108: write the same two events, with fixed ids, to `root`'s log
    /// before anything opens the store, so two stores answer with the same
    /// ids. The first open's coverage pass indexes them. Both hold the phrase
    /// `rust tokio`, which is what the one piece `rust::tokio` matches.
    #[cfg(unix)]
    fn seed_rust_tokio_log(root: &AgentRoot) {
        use chrono::{DateTime, Utc};
        for (suffix, content) in [
            ('0', "rust tokio channel closed early"),
            ('1', "the rust tokio runtime in the integration tests"),
        ] {
            let id = EventId::parse(&format!("evt_01ARZ3NDEKTSV4RRFFQ69G5FA{suffix}"))
                .expect("valid event id");
            append_to_log(
                root,
                &AgentLearning {
                    x_source: None,
                    schema_version: "1.0.0".to_string(),
                    id,
                    timestamp: DateTime::parse_from_rfc3339("2026-05-22T10:00:00Z")
                        .unwrap()
                        .with_timezone(&Utc),
                    pain: 7.0,
                    importance: 8.0,
                    pinned: false,
                    skill_action: "rust::tokio".to_string(),
                    source_harness: "test-harness".to_string(),
                    content: content.to_string(),
                },
            );
        }
    }

    /// The `id` of each `search_nodes` hit, in order.
    #[cfg(unix)]
    fn result_ids(result: &CallToolResult) -> Vec<String> {
        let json: serde_json::Value =
            serde_json::from_str(&tool_text(result)).expect("results JSON");
        json["results"]
            .as_array()
            .expect("results array")
            .iter()
            .map(|hit| hit["id"].as_str().expect("hit id").to_owned())
            .collect()
    }

    // ── BZR-1437: a search sees every append acked before it ─────────────────

    /// An index cadence no test reaches, so only a commit before the recall
    /// can make an append visible.
    #[cfg(unix)]
    const NO_CADENCE: std::time::Duration = std::time::Duration::from_secs(3600);

    /// `dreamd mcp`'s in-process topology with a cadence the test picks: one
    /// writer lock, an index, and a coordinator wired to that index.
    #[cfg(unix)]
    struct PinnedSession {
        server: MemoryMcpServer,
        index: Arc<TantivyIndexHandle>,
        _supervisor: crate::server::Supervisor,
        _lock: crate::writer_lock::WriterLock,
    }

    #[cfg(unix)]
    fn pinned_session(root: &AgentRoot, cadence: std::time::Duration) -> PinnedSession {
        use crate::server::{Supervisor, COORDINATOR_CHANNEL_CAPACITY};

        let lock = writer_lock(root);
        let index =
            Arc::new(TantivyIndexHandle::open(root, &lock, cadence).expect("open the index"));
        let supervisor = Supervisor::start(
            root,
            &lock,
            COORDINATOR_CHANNEL_CAPACITY,
            Some(index.sender()),
        )
        .expect("start the coordinator");
        let server = MemoryMcpServer::with_coordinator_and_index(
            root.clone(),
            &supervisor,
            Arc::clone(&index),
        );
        PinnedSession {
            server,
            index,
            _supervisor: supervisor,
            _lock: lock,
        }
    }

    /// The text of a tool result.
    #[cfg(unix)]
    fn tool_text(result: &rmcp::model::CallToolResult) -> String {
        result
            .content
            .iter()
            .find_map(|c| c.as_text().map(|t| t.text.clone()))
            .expect("text content present")
    }

    /// `append_node` with `content`; returns the minted id.
    #[cfg(unix)]
    async fn append_text(server: &MemoryMcpServer, content: &str) -> String {
        use rmcp::handler::server::wrapper::Parameters;

        let result = server
            .append_node(Parameters(AppendNodeParams {
                x_source: None,
                content: content.to_string(),
                source_harness: "test-harness".to_string(),
                skill_action: "rust::bzr1437".to_string(),
                pain: Some(6.0),
                importance: Some(7.0),
                client_dedup_key: None,
                trust_cap: None,
                content_origin: None,
            }))
            .await
            .expect("append_node ok");
        let parsed: serde_json::Value =
            serde_json::from_str(&tool_text(&result)).expect("valid json");
        parsed["id"].as_str().expect("a minted id").to_owned()
    }

    /// `search_nodes` for `query`; returns each hit as JSON. A tool error
    /// fails the test.
    #[cfg(unix)]
    async fn search_hits(server: &MemoryMcpServer, query: &str, k: u32) -> Vec<serde_json::Value> {
        use rmcp::handler::server::wrapper::Parameters;

        let result = server
            .search_nodes(Parameters(SearchNodesParams {
                query: query.to_string(),
                k: Some(k),
                min_trust: None,
                mode: None,
            }))
            .await
            .expect("search_nodes ok");
        let parsed: serde_json::Value =
            serde_json::from_str(&tool_text(&result)).expect("valid json");
        parsed["results"].as_array().expect("results array").clone()
    }

    /// `search_nodes` for `query`; returns each hit's content. A tool error
    /// fails the test.
    #[cfg(unix)]
    async fn search_contents(server: &MemoryMcpServer, query: &str, k: u32) -> Vec<String> {
        search_hits(server, query, k)
            .await
            .iter()
            .map(|r| r["content"].as_str().unwrap_or("").to_owned())
            .collect()
    }

    /// The `id` of the hit whose `content` is `content`, or `None` when no hit
    /// has that content. A matching hit with no `id` key gives `Some(Null)`.
    #[cfg(unix)]
    fn id_of_hit(hits: &[serde_json::Value], content: &str) -> Option<serde_json::Value> {
        hits.iter()
            .find(|r| r["content"] == content)
            .map(|r| r.get("id").cloned().unwrap_or(serde_json::Value::Null))
    }

    /// BZR-1468 test 5: in-process, the hit for an append carries the id
    /// `append_node` returned.
    #[cfg(unix)]
    #[tokio::test]
    async fn search_nodes_in_process_hit_carries_the_appended_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let s = pinned_session(&root, NO_CADENCE);

        let content = "bzr1468 snorkelwisp in-process";
        let id = append_text(&s.server, content).await;
        let hits = search_hits(&s.server, "snorkelwisp", 5).await;

        assert_eq!(
            id_of_hit(&hits, content),
            Some(serde_json::Value::String(id)),
            "the hit must carry the appended id; got {hits:?}"
        );
    }

    /// The ticket's case: in-process, no daemon. The first search after an
    /// append finds it.
    #[cfg(unix)]
    #[tokio::test]
    async fn search_nodes_in_process_finds_an_append_from_the_same_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let s = pinned_session(&root, NO_CADENCE);

        let id = append_text(&s.server, "bzr1437 zorbleflux in-process").await;
        let hits = search_contents(&s.server, "zorbleflux", 5).await;

        assert!(
            hits.iter().any(|c| c == "bzr1437 zorbleflux in-process"),
            "the first search must find the append; got {hits:?}"
        );
        assert_eq!(
            s.index
                .commit_mark()
                .last_indexed_id
                .map(|i| i.as_str().to_owned()),
            Some(id),
            "the search committed the append"
        );
    }

    /// A daemon over UDS whose booted project has a pinned index and a
    /// coordinator wired to it, as `dreamd watch` boots one. Returns the index.
    #[cfg(unix)]
    async fn spawn_daemon_with_primary(
        root: &AgentRoot,
        canonical: std::path::PathBuf,
        registry_path: std::path::PathBuf,
        sock_path: &std::path::Path,
        cadence: std::time::Duration,
    ) -> Arc<TantivyIndexHandle> {
        use crate::server::uds_server::{bind_api_socket, serve_uds};
        use crate::server::{build_router, AppState, Supervisor, COORDINATOR_CHANNEL_CAPACITY};

        let lock = writer_lock(root);
        let index =
            Arc::new(TantivyIndexHandle::open(root, &lock, cadence).expect("open the index"));
        let supervisor = Supervisor::start(
            root,
            &lock,
            COORDINATOR_CHANNEL_CAPACITY,
            Some(index.sender()),
        )
        .expect("start the coordinator");
        let state = AppState::new(
            registry_path,
            supervisor,
            nix::unistd::Uid::current().as_raw(),
        )
        .with_primary(canonical, Arc::clone(&index));
        let router = build_router(state);
        let listener = bind_api_socket(sock_path).expect("bind api socket");
        tokio::spawn(async move {
            serve_uds(listener, router).await.ok();
        });
        // Let the accept loop start before the first client connect.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        index
    }

    /// The same sequence through a running daemon: `append_node` then
    /// `search_nodes`, proxied over UDS. The first search finds the append.
    #[cfg(unix)]
    #[tokio::test]
    async fn search_nodes_through_the_daemon_finds_an_append_from_the_same_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let root = setup_agent_root(&canonical);
        let canonical_str = canonical.to_str().expect("utf-8 path").to_owned();
        let registry_path = dir.path().join("registry.toml");
        write_registry(&registry_path, &canonical_str);
        let sock_path = dir.path().join("d.sock");
        let index = spawn_daemon_with_primary(
            &root,
            canonical.clone(),
            registry_path,
            &sock_path,
            NO_CADENCE,
        )
        .await;
        let server = MemoryMcpServer::with_remote(sock_path, canonical_str);

        let id = append_text(&server, "bzr1437 quillwhisk daemon").await;
        let hits = search_contents(&server, "quillwhisk", 5).await;

        assert!(
            hits.iter().any(|c| c == "bzr1437 quillwhisk daemon"),
            "the first search through the daemon must find the append; got {hits:?}"
        );
        assert_eq!(
            index
                .commit_mark()
                .last_indexed_id
                .map(|i| i.as_str().to_owned()),
            Some(id),
            "the search committed the append"
        );
    }

    /// BZR-1468 test 6: through the daemon, which passes its body through, the
    /// hit for an append carries the id `append_node` returned.
    #[cfg(unix)]
    #[tokio::test]
    async fn search_nodes_through_the_daemon_hit_carries_the_appended_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let canonical = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let root = setup_agent_root(&canonical);
        let canonical_str = canonical.to_str().expect("utf-8 path").to_owned();
        let registry_path = dir.path().join("registry.toml");
        write_registry(&registry_path, &canonical_str);
        let sock_path = dir.path().join("d.sock");
        let _index = spawn_daemon_with_primary(
            &root,
            canonical.clone(),
            registry_path,
            &sock_path,
            NO_CADENCE,
        )
        .await;
        let server = MemoryMcpServer::with_remote(sock_path, canonical_str);

        let content = "bzr1468 snorkelwisp daemon";
        let id = append_text(&server, content).await;
        let hits = search_hits(&server, "snorkelwisp", 5).await;

        assert_eq!(
            id_of_hit(&hits, content),
            Some(serde_json::Value::String(id)),
            "the hit through the daemon must carry the appended id; got {hits:?}"
        );
    }

    /// FIFO: every append acked before a search is in its results, those made
    /// one after another and those made at the same time.
    #[cfg(unix)]
    #[tokio::test]
    async fn search_nodes_sees_every_append_acked_before_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let s = pinned_session(&root, NO_CADENCE);

        let mut expected = Vec::new();
        for i in 0..20 {
            let content = format!("bzr1437 glimmerstat serial {i}");
            append_text(&s.server, &content).await;
            expected.push(content);
        }
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..10 {
            let server = s.server.clone();
            let content = format!("bzr1437 glimmerstat concurrent {i}");
            expected.push(content.clone());
            tasks.spawn(async move { append_text(&server, &content).await });
        }
        while let Some(joined) = tasks.join_next().await {
            joined.expect("append task");
        }

        let hits = search_contents(&s.server, "glimmerstat", 100).await;
        for content in &expected {
            assert!(
                hits.contains(content),
                "{content:?} was acked before the search and must be in it; got {} hits",
                hits.len()
            );
        }
        assert_eq!(hits.len(), expected.len(), "no other hits: {hits:?}");
    }

    /// R1: a search with nothing pending sends the indexer no commit request,
    /// before any append and after an append is committed. The first search
    /// after an append sends one.
    #[cfg(unix)]
    #[tokio::test]
    async fn searches_with_nothing_pending_send_no_commit_request() {
        use std::sync::atomic::Ordering::SeqCst;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let s = pinned_session(&root, NO_CADENCE);
        let flushes = || s.index.counts().flush_requests.load(SeqCst);

        for _ in 0..5 {
            search_contents(&s.server, "nothingyet", 5).await;
        }
        assert_eq!(flushes(), 0, "no append yet: no commit request");

        append_text(&s.server, "bzr1437 pendingonce").await;
        search_contents(&s.server, "pendingonce", 5).await;
        assert_eq!(flushes(), 1, "the first search after an append asks once");

        for _ in 0..5 {
            search_contents(&s.server, "pendingonce", 5).await;
        }
        assert_eq!(flushes(), 1, "the append is committed: no further request");
    }

    /// R1: a burst of searches after one append causes one commit, and every
    /// search in it finds the append.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_burst_of_searches_after_one_append_commits_once() {
        use std::sync::atomic::Ordering::SeqCst;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let s = pinned_session(&root, NO_CADENCE);
        let commits = || s.index.counts().commits.load(SeqCst);
        let before = commits();

        append_text(&s.server, "bzr1437 burstwhistle").await;
        for i in 0..10 {
            let hits = search_contents(&s.server, "burstwhistle", 5).await;
            assert!(
                hits.iter().any(|c| c == "bzr1437 burstwhistle"),
                "search {i} of the burst missed the append: {hits:?}"
            );
        }
        assert_eq!(commits() - before, 1, "one append, one commit");
    }

    /// R2: when the indexer does not commit within the recall wait, the search
    /// answers from the last commit with no error. The late commit still lands,
    /// and the next search finds it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stalled_indexer_times_out_and_search_answers_from_the_last_commit() {
        use crate::server::indexer_actor::FLUSH_STALL;
        use crate::server::tantivy_handle::RECALL_FLUSH_TIMEOUT;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let s = pinned_session(&root, NO_CADENCE);

        append_text(&s.server, "bzr1437 stallprobe alpha").await;
        let hits = search_contents(&s.server, "stallprobe", 5).await;
        assert!(
            hits.iter().any(|c| c.ends_with("alpha")),
            "the first search commits alpha: {hits:?}"
        );

        let stall = root.dreamd_dir().join("failpoint-flush-stall");
        std::fs::write(&stall, b"").expect("arm the stall");
        append_text(&s.server, "bzr1437 stallprobe beta").await;
        let started = Instant::now();
        let hits = search_contents(&s.server, "stallprobe", 5).await;
        let waited = started.elapsed();
        std::fs::remove_file(&stall).expect("disarm the stall");

        assert!(
            waited >= RECALL_FLUSH_TIMEOUT,
            "the search waits for the indexer: {waited:?}"
        );
        assert!(
            waited < FLUSH_STALL,
            "the search must not wait out the stall: {waited:?}"
        );
        assert!(
            hits.iter().any(|c| c.ends_with("alpha")),
            "the search answers from the last commit: {hits:?}"
        );
        assert!(
            !hits.iter().any(|c| c.ends_with("beta")),
            "beta is not committed yet: {hits:?}"
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        while s.index.commit_mark().committed_appends < 2 {
            assert!(Instant::now() < deadline, "the stalled commit never landed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let hits = search_contents(&s.server, "stallprobe", 5).await;
        assert!(
            hits.iter().any(|c| c.ends_with("beta")),
            "the late commit is visible: {hits:?}"
        );
    }

    /// DRM-51 test 20: in-process `dreamd mcp` stops writing once its store is
    /// deleted, and both tools answer `-32600` with the message for `mcp`.
    #[cfg(unix)]
    #[tokio::test]
    async fn in_process_tools_name_a_replaced_store() {
        use crate::server::ProjectRuntime;
        use crate::writer_lock::StoreReplaced;
        use rmcp::handler::server::wrapper::Parameters;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = setup_agent_root(dir.path());
        let runtime = ProjectRuntime::open(&root, WriterKind::Mcp).expect("open project runtime");
        let server = MemoryMcpServer::with_coordinator_and_index(
            root.clone(),
            runtime.supervisor(),
            Arc::clone(runtime.index()),
        );
        let append = |content: &str| AppendNodeParams {
            x_source: None,
            content: content.to_string(),
            source_harness: "test-harness".to_string(),
            skill_action: "rust::mcp".to_string(),
            pain: Some(6.0),
            importance: Some(7.0),
            client_dedup_key: None,
            trust_cap: None,
            content_origin: None,
        };
        let search = || SearchNodesParams {
            query: "drm51".to_string(),
            k: Some(5),
            min_trust: None,
            mode: None,
        };

        server
            .append_node(Parameters(append("in-process store drm51")))
            .await
            .expect("append_node before the clean");
        let mut found = false;
        for _ in 0..50 {
            let result = server
                .search_nodes(Parameters(search()))
                .await
                .expect("search_nodes before the clean");
            let text = result
                .content
                .iter()
                .find_map(|c| c.as_text().map(|t| t.text.clone()))
                .expect("text content present");
            if text.contains("in-process store drm51") {
                found = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(found, "search_nodes never found the append");

        std::fs::remove_dir_all(root.dreamd_dir()).expect("remove .agent/.dreamd/");
        let log = std::fs::read(root.episodic_jsonl()).unwrap();
        let expected = StoreReplaced {
            dreamd_dir: root.dreamd_dir(),
            kind: WriterKind::Mcp,
        }
        .to_string();

        let err = server
            .append_node(Parameters(append("after the clean drm51")))
            .await
            .expect_err("append_node after the clean");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_REQUEST, "{err:?}");
        assert_eq!(err.message, expected);
        let err = server
            .search_nodes(Parameters(search()))
            .await
            .expect_err("search_nodes after the clean");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_REQUEST, "{err:?}");
        assert_eq!(err.message, expected);
        assert_eq!(
            std::fs::read(root.episodic_jsonl()).unwrap(),
            log,
            "the log is not written"
        );

        drop(server);
        runtime.shutdown().await;
    }
}

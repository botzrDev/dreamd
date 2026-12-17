//! dreamd core engine: episodic actor, Tantivy BM25 index, dream cycle, MCP,
//! and the daemon's HTTP server (a Unix domain socket on Unix, loopback TCP
//! with a bearer token elsewhere).
//!
//! Path resolution goes through [`layout`]. All call sites must resolve
//! `.agent/` and `~/.agent/` via [`AgentRoot`] / [`DaemonHome`] rather than
//! building path strings.

pub mod audit;
pub mod autobiography;
pub mod bisect;
#[cfg(unix)]
pub mod client;
pub mod clients;
pub mod collector;
pub mod config;
pub mod consolidation;
pub mod coordinator;
pub mod copies;
#[cfg(all(test, unix))]
mod crash_sweep;
pub mod daemon_client;
pub mod daemon_state;
pub mod decay;
pub mod dream_cycle;
pub mod episodic;
pub mod forget;
pub mod holdout;
pub mod id_minter;
pub mod index;
pub mod ingress;
pub mod invariants;
pub mod io;
pub mod labels;
pub mod launcher;
pub mod layout;
pub mod lessons;
pub mod llm;
pub mod mcp;
pub mod memory_diff;
pub mod memory_store;
pub mod migrate;
pub mod observability;
pub mod plan;
pub mod privacy;
pub mod project_token;
pub mod proof;
pub mod provenance;
pub mod recurrence;
pub mod redaction;
pub mod registry;
pub mod report;
pub mod retention;
pub mod review;
pub mod salience;
pub mod signing;
pub mod trust;
pub use salience::{salience_with_context, RecurrenceContext};
#[cfg(test)]
mod test_support;
pub mod undo_cycle;
pub mod verify;
pub mod wal;
pub mod writer_lock;

pub use collector::{
    recall, recall_exact, score_by_salience, ArchiveIndex, RecallMode, RecallResult,
    SalienceCollector,
};
pub use migrate::{IdentityMigration, MigrateError, Migration, MigrationRegistry};
pub use recurrence::{ClusterCounts, RecallReader};

pub mod captures;
pub mod server;
pub mod snapshot;
pub mod sources;
pub mod stage;
#[cfg(feature = "vectors")]
pub mod vectors;

pub use layout::{AgentRoot, DaemonHome, LayoutError, DEFAULT_WORKSPACE_MD, GITIGNORE_SNIPPET};

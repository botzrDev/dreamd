//! Typed `.agent/.dreamd/state.json` and the single read-modify-write path
//! that owns it (AILAB-167).
//!
//! [`crate::wal`]'s cycle edges and [`crate::autobiography`]'s skip marker
//! write the same live file, and neither may drop the other's keys: a cycle
//! that rebuilt the file from scratch would erase the skip marker doctor
//! reports, and would null out `last_dream_cycle_at` when it had no timestamp
//! to hand. `dreamd init` scaffolds the file once; every later write goes
//! through [`update_daemon_state`].
//!
//! This module owns the one typed read-modify-write path, so "not patched"
//! means "preserved": callers name only the fields they are changing and
//! everything else round-trips off disk. It is a third module rather than
//! living in `wal` because [`DaemonState`] needs [`AutobiographySkip`] and both
//! writers need the writer — putting either half in `wal.rs` makes a
//! `wal → autobiography → wal` compile cycle.

use serde::{Deserialize, Serialize};

use crate::io::write_atomic;
use crate::layout::AgentRoot;

/// Schema version for daemon state (`state.json`). Versions independently of
/// the record schema (`dreamd_protocol::RECORD_SCHEMA_VERSION`).
pub const STATE_SCHEMA_VERSION: &str = "1.0";

#[derive(Debug, thiserror::Error)]
pub enum DaemonStateError {
    /// Reading or writing `state.json` failed.
    #[error(".agent/.dreamd/state.json I/O: {0}")]
    Io(#[from] std::io::Error),
    /// `state.json` is not valid JSON for [`DaemonState`], or the new state
    /// failed to serialize. The message names the file and the fix, because
    /// every writer that takes the lock reads it (DMD-88).
    #[error(
        ".agent/.dreamd/state.json is not valid: {0}. Run `dreamd doctor --repair` to move it aside and reset it"
    )]
    Json(#[from] serde_json::Error),
}

/// State.json field that surfaces in `dreamd doctor`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutobiographySkip {
    pub at: i64,
    pub reason: String,
    pub files: Vec<String>,
}

/// What the last dream cycle left in the two tracked files (BZR-1467). The
/// autobiography start check reads it to tell dreamd's writes from the user's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutobiographyBaseline {
    /// SHA-256 (lowercase hex) of `LESSONS.md`; `None` when the cycle left no file.
    pub lessons_sha256: Option<String>,
    /// Length in bytes of the episodic log the cycle left.
    pub log_len: u64,
    /// SHA-256 (lowercase hex) of those `log_len` bytes.
    pub log_sha256: String,
}

/// Typed `.agent/.dreamd/state.json`.
///
/// **Field declaration order is load-bearing**: `#[derive(Serialize)]` emits
/// declaration order, and `dream_cycle_snapshot__state_json.snap` pins
/// BTreeMap-alphabetical key order (serde_json has no `preserve_order`
/// feature here). Keep these six alphabetical or the snapshot breaks.
///
/// The container-level `#[serde(default)]` is what lets a *partial* on-disk
/// `state.json` — e.g. `{"schema_version":"1.0","daemon_version":"0.0.0"}` —
/// deserialize without error instead of failing the read and blocking the
/// write.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonState {
    /// What the last cycle left in the tracked files (BZR-1467). Absent until
    /// the first cycle under 1.3.0 records one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autobiography_baseline: Option<AutobiographyBaseline>,
    pub daemon_version: String,
    /// Absent-means-no-skip: serialized only when `Some`, so clearing the
    /// marker omits the key rather than writing JSON `null`, which is the
    /// absence doctor reads as "no skip".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_autobiography_skip: Option<AutobiographySkip>,
    pub last_dream_cycle_at: Option<String>,
    pub last_dream_cycle_status: String,
    pub schema_version: String,
}

impl Default for DaemonState {
    fn default() -> Self {
        Self {
            autobiography_baseline: None,
            daemon_version: env!("CARGO_PKG_VERSION").to_string(),
            last_autobiography_skip: None,
            last_dream_cycle_at: None,
            last_dream_cycle_status: "idle".to_string(),
            schema_version: STATE_SCHEMA_VERSION.to_string(),
        }
    }
}

/// Read `state.json`. A missing file is the pre-first-write state and yields
/// [`DaemonState::default`]; an unreadable/unparseable file is an error, never
/// a silent clobber.
pub fn read_daemon_state(agent_root: &AgentRoot) -> Result<DaemonState, DaemonStateError> {
    let path = agent_root.state_json();
    if !path.exists() {
        return Ok(DaemonState::default());
    }
    Ok(serde_json::from_slice(&std::fs::read(&path)?)?)
}

/// Read-modify-write `state.json` through [`DaemonState`].
///
/// `f` patches only the fields it names; every other field round-trips from
/// disk. `daemon_version` is restamped on every write. Durability is
/// `crate::io::write_atomic`.
pub fn update_daemon_state(
    agent_root: &AgentRoot,
    f: impl FnOnce(&mut DaemonState),
) -> Result<(), DaemonStateError> {
    let path = agent_root.state_json();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut state = read_daemon_state(agent_root)?;
    f(&mut state);
    state.daemon_version = env!("CARGO_PKG_VERSION").to_string();
    let json = serde_json::to_string_pretty(&state)?;
    write_atomic(&path, json.as_bytes())?;
    Ok(())
}

/// Move an unparseable `state.json` aside and write a fresh one (DMD-88). The
/// caller holds the project writer lock.
///
/// A missing or valid file is left as it is and returns `Ok(None)`. Otherwise
/// the file is renamed, keeping its bytes, to `state.json.corrupt-YYYY-MM-DD`
/// (UTC, then `-2`, `-3`, … when that name exists), a default state is
/// written, and the sidecar's path is returned. A default state reads as no
/// cycle in progress, no autobiography skip and no baseline; the next cycle
/// writes them again.
pub fn quarantine_unparseable(
    agent_root: &AgentRoot,
) -> Result<Option<std::path::PathBuf>, DaemonStateError> {
    let path = agent_root.state_json();
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if serde_json::from_slice::<DaemonState>(&bytes).is_ok() {
        return Ok(None);
    }
    let date = chrono::Utc::now().format("%Y-%m-%d");
    let mut dest = path.with_file_name(format!("state.json.corrupt-{date}"));
    let mut n = 2u32;
    while dest.exists() {
        dest = path.with_file_name(format!("state.json.corrupt-{date}-{n}"));
        n += 1;
    }
    std::fs::rename(&path, &dest)?;
    update_daemon_state(agent_root, |_| {})?;
    Ok(Some(dest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{unique_tmpdir, DirGuard};
    use std::fs;

    fn setup_root(label: &str) -> (AgentRoot, DirGuard) {
        let dir = unique_tmpdir(label);
        fs::create_dir_all(&dir).unwrap();
        let root = AgentRoot::new(&dir);
        fs::create_dir_all(root.dreamd_dir()).unwrap();
        let guard = DirGuard(dir);
        (root, guard)
    }

    fn skip_fixture() -> AutobiographySkip {
        AutobiographySkip {
            at: 42,
            reason: "user_dirty_tree".to_string(),
            files: vec![".agent/semantic/LESSONS.md".to_string()],
        }
    }

    #[test]
    fn read_daemon_state_defaults_when_file_missing() {
        let (root, _g) = setup_root("state-missing");
        assert!(!root.state_json().exists());

        let state = read_daemon_state(&root).unwrap();
        assert_eq!(state.last_dream_cycle_status, "idle");
        assert_eq!(state.last_dream_cycle_at, None);
        assert!(state.last_autobiography_skip.is_none());
        assert_eq!(state.schema_version, STATE_SCHEMA_VERSION);
    }

    #[test]
    fn update_preserves_unpatched_fields() {
        let (root, _g) = setup_root("state-preserve");

        update_daemon_state(&root, |s| {
            s.last_autobiography_skip = Some(skip_fixture());
        })
        .unwrap();

        // A second writer that names only the status must not eat the skip.
        update_daemon_state(&root, |s| {
            s.last_dream_cycle_status = "in_progress".to_string();
        })
        .unwrap();

        let state = read_daemon_state(&root).unwrap();
        assert_eq!(state.last_dream_cycle_status, "in_progress");
        let skip = state
            .last_autobiography_skip
            .expect("skip marker must survive an unrelated patch");
        assert_eq!(skip.reason, "user_dirty_tree");
        assert_eq!(skip.at, 42);
        assert_eq!(skip.files, vec![".agent/semantic/LESSONS.md".to_string()]);
    }

    #[test]
    fn skip_none_omits_the_key() {
        let (root, _g) = setup_root("state-skip-omitted");

        update_daemon_state(&root, |s| {
            s.last_autobiography_skip = Some(skip_fixture());
        })
        .unwrap();
        update_daemon_state(&root, |s| s.last_autobiography_skip = None).unwrap();

        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(root.state_json()).unwrap()).unwrap();
        assert!(
            raw.get("last_autobiography_skip").is_none(),
            "clearing the marker must OMIT the key, not write JSON null: {raw}",
        );
    }

    /// DMD-88 (T131-05): the error names the file and the fix, never the WAL.
    #[test]
    fn unparseable_state_json_error_names_the_file() {
        let (root, _g) = setup_root("state-unparseable-message");
        fs::write(root.state_json(), b"{1: 2}").unwrap();
        let msg = read_daemon_state(&root).unwrap_err().to_string();
        assert!(
            msg.contains(".agent/.dreamd/state.json is not valid"),
            "{msg}"
        );
        assert!(msg.contains("dreamd doctor --repair"), "{msg}");
        assert!(!msg.contains("WAL"), "{msg}");
    }

    #[test]
    fn quarantine_moves_an_unparseable_state_aside_and_resets_it() {
        let (root, _g) = setup_root("state-quarantine");
        let path = root.state_json();
        fs::write(&path, b"{1: 2}").unwrap();

        let sidecar = quarantine_unparseable(&root)
            .unwrap()
            .expect("an unparseable file is moved aside");
        assert_eq!(
            fs::read(&sidecar).unwrap(),
            b"{1: 2}",
            "the sidecar keeps the bytes"
        );
        assert!(sidecar
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("state.json.corrupt-"));
        assert_eq!(
            read_daemon_state(&root).unwrap().last_dream_cycle_status,
            "idle"
        );

        // A second corrupt file gets the next name; a valid or missing one is left alone.
        fs::write(&path, b"nope").unwrap();
        let second = quarantine_unparseable(&root).unwrap().unwrap();
        assert_ne!(second, sidecar);
        let before = fs::read(&path).unwrap();
        assert_eq!(quarantine_unparseable(&root).unwrap(), None);
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_file(&path).unwrap();
        assert_eq!(quarantine_unparseable(&root).unwrap(), None);
        assert!(!path.exists(), "a missing file is not created");
    }

    #[test]
    fn unparseable_state_json_is_an_error() {
        let (root, _g) = setup_root("state-unparseable");
        let path = root.state_json();
        fs::write(&path, b"{not json").unwrap();

        let err = update_daemon_state(&root, |s| {
            s.last_dream_cycle_status = "complete".to_string();
        });
        assert!(err.is_err(), "unparseable state.json must be an error");

        assert_eq!(
            fs::read(&path).unwrap(),
            b"{not json",
            "a failed read must never clobber the file",
        );
    }
}

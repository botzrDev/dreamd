//! `dreamd labels migrate [--dry-run]` (DMD-250): give events written before
//! trust labels existed one `legacy` line in `provenance/labels.jsonl`.
//!
//! The daemon and an in-process `dreamd mcp` run the same migration when they
//! open the store, so this command is for checking (`--dry-run`, read-only,
//! no lock) and for a store no dreamd has opened since labels shipped. A real
//! run takes the project writer lock, so it refuses while another dreamd
//! writes the store; that dreamd migrated the store when it opened it.

use std::io::Write;
use std::path::Path;

use dreamd_core::labels::{self, LabelError};
use dreamd_core::writer_lock::{WriterKind, WriterLock, WriterLockError};
use dreamd_core::{AgentRoot, LayoutError};

/// Why `dreamd labels migrate` failed.
#[derive(Debug)]
pub enum LabelsCliError {
    /// No `.agent/` store found walking up from `cwd`. Exit 2.
    NotFound,
    /// Another writer holds the project lock.
    WriterLock(WriterLockError),
    /// Reading the log or writing label lines failed.
    Labels(LabelError),
    /// Output failure.
    Io(std::io::Error),
}

impl From<std::io::Error> for LabelsCliError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<LabelError> for LabelsCliError {
    fn from(e: LabelError) -> Self {
        Self::Labels(e)
    }
}

impl std::fmt::Display for LabelsCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no .agent/ directory found. Run `dreamd init` first"),
            Self::WriterLock(e) => write!(
                f,
                "{e}. A running dreamd migrates labels when it opens the store; \
                 `dreamd labels migrate --dry-run` shows what is left"
            ),
            Self::Labels(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LabelsCliError {}

/// `dreamd labels migrate` entry point.
///
/// stdout: one line, `labels_migrate: live_events=<n> already_labelled=<n>
/// migrated=<n> left_unlabelled=<n>`, with `would_migrate=` in place of
/// `migrated=` under `--dry-run`.
pub fn migrate(
    cwd: &Path,
    dry_run: bool,
    now_sec: i64,
    out: &mut impl Write,
) -> Result<(), LabelsCliError> {
    let root = match AgentRoot::discover(cwd) {
        Ok(r) => r,
        Err(LayoutError::NotFound) => return Err(LabelsCliError::NotFound),
    };
    let _lock = if dry_run {
        None
    } else {
        Some(WriterLock::acquire(&root, WriterKind::Labels).map_err(LabelsCliError::WriterLock)?)
    };
    let report = labels::migrate_to_legacy(&root, now_sec, dry_run)?;
    writeln!(
        out,
        "labels_migrate: live_events={} already_labelled={} {}={} left_unlabelled={}",
        report.live_events,
        report.already_labelled,
        if dry_run { "would_migrate" } else { "migrated" },
        report.migrated,
        report.left_unlabelled,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dreamd_protocol::{AgentLearning, EventId, RECORD_SCHEMA_VERSION};

    fn record(id: &str) -> String {
        let l = AgentLearning {
            x_source: None,
            schema_version: RECORD_SCHEMA_VERSION.to_string(),
            id: EventId::parse(id).unwrap(),
            timestamp: chrono::DateTime::parse_from_rfc3339("2026-11-01T00:00:00Z")
                .unwrap()
                .into(),
            pain: 5.0,
            importance: 5.0,
            pinned: false,
            skill_action: "rust::test".into(),
            source_harness: "cursor".into(),
            content: "c".into(),
        };
        serde_json::to_string(&l).unwrap() + "\n"
    }

    #[test]
    fn dry_run_writes_nothing_then_a_run_migrates_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        std::fs::create_dir_all(root.episodic_jsonl().parent().unwrap()).unwrap();
        let log =
            record("evt_01ARZ3NDEKTSV4RRFFQ69G5FA0") + &record("evt_01ARZ3NDEKTSV4RRFFQ69G5FA1");
        std::fs::write(root.episodic_jsonl(), &log).unwrap();

        let mut out = Vec::new();
        migrate(dir.path(), true, 1_764_000_000, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "labels_migrate: live_events=2 already_labelled=0 would_migrate=2 left_unlabelled=0\n"
        );
        assert!(!root.provenance_labels().exists());

        let mut out = Vec::new();
        migrate(dir.path(), false, 1_764_000_000, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "labels_migrate: live_events=2 already_labelled=0 migrated=2 left_unlabelled=0\n"
        );
        let mut out = Vec::new();
        migrate(dir.path(), false, 1_764_000_000, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "labels_migrate: live_events=2 already_labelled=2 migrated=0 left_unlabelled=0\n"
        );
        // The committed log is untouched.
        assert_eq!(std::fs::read_to_string(root.episodic_jsonl()).unwrap(), log);
    }

    #[test]
    fn no_store_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        assert!(matches!(
            migrate(dir.path(), true, 0, &mut out),
            Err(LabelsCliError::NotFound)
        ));
    }
}

//! `dreamd audit export --out DIR [--receipt FILE]...`: write the audit
//! bundle, one folder an auditor can check offline (DMD-144).
//!
//! Read only on the store: no writer lock, no daemon, no new stored root.
//! The bundle is [`dreamd_core::audit`]; `dreamd verify --bundle` checks it.
//! The format is in `docs/provenance.md`, "Audit bundle".

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use dreamd_core::audit::{self, ExportError};
use dreamd_core::provenance::ProvenanceFiles;
use dreamd_core::signing::{self, key_id, ProvenanceKey};
use dreamd_core::AgentRoot;

/// Why `dreamd audit export` wrote no bundle.
#[derive(Debug)]
pub enum AuditCliError {
    /// No `.agent/` store found walking up from `cwd`. Exit 2.
    NotFound,
    /// Nothing to export, a bad `--out` or `--receipt`, or a write failed.
    /// Exit 1.
    Export(ExportError),
    Io(io::Error),
}

impl From<io::Error> for AuditCliError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl std::fmt::Display for AuditCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no .agent/ directory found. Run `dreamd init` first."),
            Self::Export(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for AuditCliError {}

/// The provenance key, if one exists. The export never creates a key: a
/// bundle signed by a key nothing else in the store carries tells the
/// auditor nothing.
fn existing_key() -> Option<ProvenanceKey> {
    let path = signing::default_key_path()?;
    match ProvenanceKey::load(&path) {
        Ok(k) => Some(k),
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "could not read the provenance key; the manifest is unsigned"
            );
            None
        }
    }
}

/// Write the bundle for the store above `cwd` into `out_dir`, and print one
/// summary line and the command that checks it.
pub fn export(
    cwd: &Path,
    out_dir: &Path,
    receipts: &[PathBuf],
    now_sec: i64,
    out: &mut impl Write,
) -> Result<(), AuditCliError> {
    let root = AgentRoot::discover(cwd).map_err(|_| AuditCliError::NotFound)?;
    let key = existing_key();
    let summary = audit::export(
        &ProvenanceFiles::of(&root),
        out_dir,
        receipts,
        key.as_ref(),
        now_sec,
    )
    .map_err(AuditCliError::Export)?;
    let m = &summary.manifest;
    let signed = match &m.signature {
        Some(sig) => format!("signed=true key={}", key_id(&sig.public_key)),
        None => "signed=false".to_owned(),
    };
    writeln!(
        out,
        "audit: bundle={} files={} ledger_lines={} stored_roots={} removals={} receipts={} \
         labels={} review={} newest_root={} uncovered_ledger_lines={} {signed}",
        out_dir.display(),
        m.files.len(),
        summary.ledger_lines,
        summary.stored_roots,
        summary.removals,
        summary.receipts,
        summary.labels,
        summary.review,
        m.newest_root.as_deref().unwrap_or("none"),
        m.uncovered_ledger_lines,
    )?;
    if summary.roots_dropped > 0 {
        writeln!(
            out,
            "audit: note roots_left_out={} (stored while the export read the files; the next export includes them)",
            summary.roots_dropped
        )?;
    }
    if m.signature.is_none() {
        writeln!(
            out,
            "audit: note the manifest is unsigned: no provenance key in ~/.agent/provenance_key.json"
        )?;
    }
    writeln!(
        out,
        "audit: check it with: dreamd verify --bundle {}",
        out_dir.display()
    )?;
    Ok(())
}

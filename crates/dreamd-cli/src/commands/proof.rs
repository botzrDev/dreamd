//! `dreamd proof <EVENT_ID> [--out PATH]`: write the membership proof for
//! one event under the newest signed stored root (DMD-128).
//!
//! Read only. Takes no project writer lock and needs no daemon. The proof is
//! [`dreamd_core::proof::Proof`]; `dreamd verify` checks it. The format is in
//! `docs/provenance.md`, "Proof object".

use std::io::{self, Write};
use std::path::Path;

use dreamd_core::proof::{self, ProofError};
use dreamd_core::provenance::ProvenanceFiles;
use dreamd_core::AgentRoot;
use dreamd_protocol::EventId;

/// Why `dreamd proof` wrote nothing.
#[derive(Debug)]
pub enum ProofCliError {
    /// No `.agent/` store found walking up from `cwd`. Exit 2.
    NotFound,
    /// The argument is not an event id. Exit 2.
    BadId(String),
    /// No proof can be built, or the output could not be written. Exit 1.
    Proof(ProofError),
    Io(io::Error),
}

impl From<io::Error> for ProofCliError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl std::fmt::Display for ProofCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no .agent/ directory found. Run `dreamd init` first."),
            Self::BadId(id) => write!(
                f,
                "not an event id: {id:?} (expected evt_ + 26 Crockford base32 characters)"
            ),
            Self::Proof(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ProofCliError {}

/// Build the proof for `id` in the store above `cwd`. With `out_path`, write
/// it there and print one summary line; without, print the proof itself.
pub fn run(
    cwd: &Path,
    id: &str,
    out_path: Option<&Path>,
    out: &mut impl Write,
) -> Result<(), ProofCliError> {
    if EventId::parse(id).is_err() {
        return Err(ProofCliError::BadId(id.to_owned()));
    }
    let root = AgentRoot::discover(cwd).map_err(|_| ProofCliError::NotFound)?;
    let proof = proof::build(&ProvenanceFiles::of(&root), id).map_err(ProofCliError::Proof)?;
    let line = proof.to_line();
    match out_path {
        Some(path) => {
            std::fs::write(path, &line)?;
            writeln!(
                out,
                "proof={} event={} root={} at={} tree_size={} signed={}",
                path.display(),
                proof.event_id,
                proof.stored_root.root,
                proof.stored_root.at,
                proof.tree_size,
                proof.stored_root.signature.is_some(),
            )?;
        }
        None => out.write_all(&line)?,
    }
    Ok(())
}

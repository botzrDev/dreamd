//! `dreamd capture` — store stdin as a captured observation (DMD-101).
//!
//! Reads stdin, then stores it with [`dreamd_core::captures::send_or_store`]:
//! through a live daemon when one answers, otherwise in this process. Either
//! way the bytes are redacted before anything is written, the blob goes to
//! `.agent/captures/blobs/` under its SHA-256, and one record is appended to
//! `.agent/captures/OBSERVATIONS.jsonl`. The project writer lock is never
//! taken, so captures from parallel tool calls all land.
//!
//! Stdout is one line: `captured <obs id> sha256=<hex> bytes=<n>
//! redactions=<n> via=<daemon|local>`. A refused capture (not UTF-8, over
//! 32 MiB, unknown kind) writes nothing and exits 1.

use std::io::{Read, Write};
use std::path::Path;

use dreamd_core::captures::{self, CaptureBody, CaptureError};
use dreamd_core::AgentRoot;

/// Why `dreamd capture` stored nothing.
#[derive(Debug)]
pub enum CaptureCliError {
    NotFound,
    Capture(CaptureError),
    Io(std::io::Error),
}

impl std::fmt::Display for CaptureCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no .agent/ directory found; run `dreamd init` first"),
            Self::Capture(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

/// Read `input` (at most one byte over the cap, so a larger input is
/// refused without being held whole) and store it.
pub fn run(
    cwd: &Path,
    mut input: impl Read,
    kind: &str,
    label: Option<String>,
    harness: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), CaptureCliError> {
    let root = AgentRoot::discover(cwd).map_err(|_| CaptureCliError::NotFound)?;
    let mut bytes = Vec::new();
    input
        .by_ref()
        .take(captures::MAX_CAPTURE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(CaptureCliError::Io)?;
    if bytes.len() > captures::MAX_CAPTURE_BYTES {
        return Err(CaptureCliError::Capture(CaptureError::TooLarge(
            bytes.len(),
        )));
    }
    let content =
        String::from_utf8(bytes).map_err(|_| CaptureCliError::Capture(CaptureError::NotUtf8))?;
    let body = CaptureBody {
        content,
        kind: kind.to_string(),
        label,
        source_harness: harness.to_string(),
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(CaptureCliError::Io)?;
    let mut notes = Vec::new();
    let res = rt.block_on(captures::send_or_store(&root, body, &mut notes));
    for note in notes {
        let _ = writeln!(err, "dreamd capture: {note}");
    }
    let (obs, via) = res.map_err(CaptureCliError::Capture)?;
    writeln!(
        out,
        "captured {} sha256={} bytes={} redactions={} via={}",
        obs.id,
        obs.sha256,
        obs.bytes,
        obs.redactions,
        via.as_str()
    )
    .map_err(CaptureCliError::Io)?;
    Ok(())
}

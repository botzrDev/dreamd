//! The observation store and its blobs (DMD-101, SPEC v0.3 draft).
//!
//! `dreamd capture` keeps captured bytes (tool output, a diff, a transcript
//! span) apart from agent notes:
//!
//! ```text
//! .agent/captures/
//!   OBSERVATIONS.jsonl               one record per capture, append-only
//!   blobs/sha256/<2 hex>/<62 hex>    the captured bytes, named by SHA-256
//! ```
//!
//! The directory is local to this machine and gitignored. It is not derived
//! state: it holds the only copy of what was captured.
//!
//! **Redaction is always on.** [`capture`] runs the 14 learn patterns over
//! the bytes and the label before anything is hashed or written, whatever
//! `config.toml` says about redaction of note content. The blob holds the
//! redacted bytes and is named by their hash. Bytes that are not UTF-8 are
//! refused, since the patterns run over text.
//!
//! **No writer lock.** Parallel tool calls capture at the same moment, and a
//! capture must not be refused because another one is running. A capture
//! takes only the store's own short lock, `captures/.lock`, and waits for it:
//! the blob write and the record append happen under it, and so does the one
//! rewrite the store allows ([`forget`]), so a capture can neither land in a
//! file `forget` is replacing nor reuse a blob `forget` is deleting. The
//! project writer lock and the daemon are never involved, and nothing in the
//! dream cycle reads this store.
//!
//! **Search.** Exact recall indexes each observation's blob in line-aligned
//! chunks of at most [`CHUNK_BYTES`] ([`chunks`]), so a detail deep in a long
//! output is found, and the hit names its lines. Default recall never
//! returns an observation.

use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::layout::AgentRoot;
use crate::sources::sha256_hex;

/// The observation kinds a capture may name (SPEC v0.3).
pub const KINDS: [&str; 4] = ["tool_output", "diff", "transcript", "span"];

/// The longest `label` kept, in bytes. A longer one is cut at a character
/// boundary.
pub const MAX_LABEL_BYTES: usize = 256;

/// The most bytes one capture stores (32 MiB). A larger input is refused.
pub const MAX_CAPTURE_BYTES: usize = 32 * 1024 * 1024;

/// The longest chunk of blob text exact recall indexes, in bytes.
pub const CHUNK_BYTES: usize = 4096;

/// The longest `truncated.by` kept, in bytes.
pub const MAX_TRUNCATED_BY_BYTES: usize = 64;

/// A record's mark that the stored bytes are only part of the output
/// (DMD-262). A receipt for a truncated capture shows the bytes that were
/// kept, never the whole output, and recall says so.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Truncated {
    /// Who cut the output: the harness that handed over only part of it
    /// (`claude-code`), or `dreamd` for its own [`MAX_CAPTURE_BYTES`] cap.
    pub by: String,
    /// The output's full length in bytes as the cutter reported it, before
    /// redaction. Absent when it is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_bytes: Option<u64>,
}

/// One line of `OBSERVATIONS.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub schema_version: String,
    /// `obs_` plus a ULID.
    pub id: String,
    pub timestamp: DateTime<Utc>,
    pub source_harness: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The blob this record names.
    pub sha256: String,
    /// The blob's length in bytes.
    pub bytes: u64,
    /// How many spans redaction replaced.
    pub redactions: u64,
    /// Present when the stored bytes are only part of the output
    /// (DMD-262). Absent for a whole capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<Truncated>,
}

/// What [`capture`] stores.
#[derive(Debug, Clone)]
pub struct CaptureRequest {
    pub content: Vec<u8>,
    pub kind: String,
    pub label: Option<String>,
    pub source_harness: String,
    /// The caller knows the content is only part of the output.
    pub truncated: Option<Truncated>,
}

/// `POST /api/v1/capture`'s body: what a client sends a live daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureBody {
    pub content: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub source_harness: String,
    /// Since 1.7.0 (DMD-262): the content is only part of the output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<Truncated>,
}

impl From<CaptureBody> for CaptureRequest {
    fn from(b: CaptureBody) -> Self {
        Self {
            content: b.content.into_bytes(),
            kind: b.kind,
            label: b.label,
            source_harness: b.source_harness,
            truncated: b.truncated,
        }
    }
}

/// Why a capture stored nothing.
#[derive(Debug)]
pub enum CaptureError {
    /// More than [`MAX_CAPTURE_BYTES`].
    TooLarge(usize),
    /// The bytes are not UTF-8.
    NotUtf8,
    /// `kind` is not one of [`KINDS`].
    UnknownKind(String),
    /// `source_harness` is empty.
    NoHarness,
    /// `truncated.by` is empty.
    NoTruncatedBy,
    Io(std::io::Error),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge(n) => write!(
                f,
                "capture is {n} bytes; the most one capture stores is {MAX_CAPTURE_BYTES} bytes (32 MiB)"
            ),
            Self::NotUtf8 => write!(
                f,
                "captured bytes are not valid UTF-8; capture redacts text, so it stores only text"
            ),
            Self::UnknownKind(k) => write!(
                f,
                "unknown capture kind {k:?}: use tool_output, diff, transcript or span"
            ),
            Self::NoHarness => write!(f, "source_harness must not be empty"),
            Self::NoTruncatedBy => write!(f, "truncated.by must not be empty"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CaptureError {}

impl From<std::io::Error> for CaptureError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// `.agent/captures/`.
pub fn captures_dir(root: &AgentRoot) -> PathBuf {
    root.agent_dir().join("captures")
}

/// `.agent/captures/OBSERVATIONS.jsonl`.
pub fn observations_jsonl(root: &AgentRoot) -> PathBuf {
    captures_dir(root).join("OBSERVATIONS.jsonl")
}

/// Where the blob named `sha256` lives. `sha256` must be 64 hex characters.
pub fn blob_path(root: &AgentRoot, sha256: &str) -> PathBuf {
    crate::sources::blobs_dir(root)
        .join("sha256")
        .join(&sha256[..2])
        .join(&sha256[2..])
}

/// Create `.agent/captures/` with its self-ignoring `.gitignore`, and
/// return it.
pub fn ensure_captures_dir(root: &AgentRoot) -> std::io::Result<PathBuf> {
    let dir = captures_dir(root);
    std::fs::create_dir_all(&dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        std::fs::write(&ignore, SELF_IGNORE)?;
    }
    Ok(dir)
}

fn lock_path(root: &AgentRoot) -> PathBuf {
    captures_dir(root).join(".lock")
}

/// `captures/.gitignore`: ignores the whole directory, itself included, so
/// a store made before the root `.gitignore` line existed still keeps its
/// captures out of git.
const SELF_IGNORE: &[u8] = b"# dreamd: captured bytes stay on this machine (SPEC v0.3)\n*\n";

fn cut_label(label: &str) -> String {
    cut_to(label, MAX_LABEL_BYTES)
}

fn cut_to(label: &str, max: usize) -> String {
    if label.len() <= max {
        return label.to_string();
    }
    let mut end = max;
    while !label.is_char_boundary(end) {
        end -= 1;
    }
    label[..end].to_string()
}

/// Store `req` under `root`: redact, write the blob (once per distinct
/// bytes), and append one observation record. Returns the record.
pub fn capture(
    root: &AgentRoot,
    req: CaptureRequest,
    now: DateTime<Utc>,
) -> Result<Observation, CaptureError> {
    if req.content.len() > MAX_CAPTURE_BYTES {
        return Err(CaptureError::TooLarge(req.content.len()));
    }
    if !KINDS.contains(&req.kind.as_str()) {
        return Err(CaptureError::UnknownKind(req.kind));
    }
    if req.source_harness.trim().is_empty() {
        return Err(CaptureError::NoHarness);
    }
    let truncated = match req.truncated {
        None => None,
        Some(t) if t.by.trim().is_empty() => return Err(CaptureError::NoTruncatedBy),
        Some(t) => Some(Truncated {
            by: cut_to(
                &crate::redaction::redact_counted(&t.by).0,
                MAX_TRUNCATED_BY_BYTES,
            ),
            original_bytes: t.original_bytes,
        }),
    };
    let text = String::from_utf8(req.content).map_err(|_| CaptureError::NotUtf8)?;
    let (text, mut hits) = crate::redaction::redact_counted(&text);
    let label = match req.label.as_deref() {
        None | Some("") => None,
        Some(l) => {
            let (l, h) = crate::redaction::redact_counted(l);
            hits += h;
            Some(cut_label(&l))
        }
    };
    let bytes = text.into_bytes();
    let sha256 = sha256_hex(&bytes);
    let record = Observation {
        schema_version: "1.0.0".to_string(),
        id: format!("obs_{}", ulid::Ulid::from_datetime(now.into())),
        timestamp: now,
        source_harness: req.source_harness,
        kind: req.kind,
        label,
        sha256,
        bytes: bytes.len() as u64,
        redactions: hits as u64,
        truncated,
    };
    let mut line = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
    line.push(b'\n');

    ensure_captures_dir(root)?;
    let _guard = crate::io::lock_exclusive(&lock_path(root))?;
    write_blob(&blob_path(root, &record.sha256), &bytes)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(observations_jsonl(root))?;
    f.write_all(&line)?;
    f.sync_data()?;
    Ok(record)
}

/// Write `bytes` to `path` once: a blob already there whose bytes hash to
/// its name is kept; anything else is replaced through a temporary file in
/// the same directory and a rename.
fn write_blob(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .parent()
        .and_then(|p| p.file_name())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
        + &path
            .file_name()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
    if let Ok(existing) = std::fs::read(path) {
        if sha256_hex(&existing) == name {
            return Ok(());
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::io::write_atomic(path, bytes)
}

/// Every observation record, in file order. A missing store is empty; a
/// line that does not parse is skipped, as for the episodic log.
pub fn read_observations(root: &AgentRoot) -> std::io::Result<Vec<Observation>> {
    let bytes = match std::fs::read(observations_jsonl(root)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(parse_lines(&bytes))
}

fn parse_lines(bytes: &[u8]) -> Vec<Observation> {
    bytes
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_slice::<Observation>(l).ok())
        .collect()
}

/// The blob of `obs`, when it is present and its bytes hash to its name.
pub fn verified_blob(root: &AgentRoot, obs: &Observation) -> Option<Vec<u8>> {
    if !is_sha256(&obs.sha256) {
        return None;
    }
    let bytes = std::fs::read(blob_path(root, &obs.sha256)).ok()?;
    (sha256_hex(&bytes) == obs.sha256).then_some(bytes)
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// One indexed piece of a blob: its text and the lines it spans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk<'a> {
    /// `"<start>-<end>"`, 1-based and inclusive.
    pub lines: String,
    pub text: &'a str,
}

/// Split `text` into line-aligned chunks of at most [`CHUNK_BYTES`]. Whole
/// lines are packed together while they fit; a line longer than the limit
/// is cut at UTF-8 boundaries, and each piece names that one line.
pub fn chunks(text: &str) -> Vec<Chunk<'_>> {
    let mut out = Vec::new();
    // (start byte, first line) of the chunk being packed.
    let mut open: Option<(usize, usize)> = None;
    let mut line_no = 0usize;
    let mut pos = 0usize;
    while pos < text.len() {
        line_no += 1;
        let end = text[pos..].find('\n').map_or(text.len(), |i| pos + i + 1);
        let len = end - pos;
        if let Some((start, first)) = open {
            if end - start > CHUNK_BYTES {
                out.push(Chunk {
                    lines: format!("{first}-{}", line_no - 1),
                    text: &text[start..pos],
                });
                open = None;
            }
        }
        if len > CHUNK_BYTES {
            let mut at = pos;
            while at < end {
                let mut cut = (at + CHUNK_BYTES).min(end);
                while !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                out.push(Chunk {
                    lines: format!("{line_no}-{line_no}"),
                    text: &text[at..cut],
                });
                at = cut;
            }
        } else if open.is_none() {
            open = Some((pos, line_no));
        }
        pos = end;
    }
    if let Some((start, first)) = open {
        out.push(Chunk {
            lines: format!("{first}-{line_no}"),
            text: &text[start..],
        });
    }
    out
}

/// What happened to the blob of a forgotten observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobFate {
    /// Deleted: no remaining record named it.
    Deleted,
    /// Kept: another record names the same bytes.
    Shared,
    /// It was not there.
    Missing,
}

impl BlobFate {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deleted => "deleted",
            Self::Shared => "kept_shared",
            Self::Missing => "missing",
        }
    }
}

/// The result of [`forget`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgetObservation {
    /// The store held the id.
    pub removed: bool,
    /// The blob the record named, when it held one.
    pub sha256: Option<String>,
    pub blob: Option<BlobFate>,
}

/// Remove every record with `id` from the store, then its blob unless
/// another record names the same bytes. With `dry_run` nothing is written
/// and the result says what would happen.
///
/// The store is rewritten through a temporary file and a rename, under the
/// capture lock, so a capture running at the same moment lands before or
/// after the rewrite, never in the replaced file. Lines that do not parse
/// are kept as they are.
pub fn forget(root: &AgentRoot, id: &str, dry_run: bool) -> std::io::Result<ForgetObservation> {
    let path = observations_jsonl(root);
    if !path.exists() {
        return Ok(ForgetObservation {
            removed: false,
            sha256: None,
            blob: None,
        });
    }
    let _guard = if dry_run {
        None
    } else {
        Some(crate::io::lock_exclusive(&lock_path(root))?)
    };
    let bytes = std::fs::read(&path)?;
    let mut kept: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut sha = None;
    let mut removed = false;
    for raw in bytes.split_inclusive(|b| *b == b'\n') {
        let body = raw.strip_suffix(b"\n").unwrap_or(raw);
        if let Ok(obs) = serde_json::from_slice::<Observation>(body) {
            if obs.id == id {
                removed = true;
                sha = Some(obs.sha256);
                continue;
            }
        }
        kept.extend_from_slice(raw);
    }
    if !removed {
        return Ok(ForgetObservation {
            removed: false,
            sha256: None,
            blob: None,
        });
    }
    let sha = sha.expect("a removed record names a blob");
    let shared = parse_lines(&kept).iter().any(|o| o.sha256 == sha);
    let blob_file = is_sha256(&sha).then(|| blob_path(root, &sha));
    let present = blob_file.as_ref().is_some_and(|p| p.exists());
    let fate = if shared {
        BlobFate::Shared
    } else if present {
        BlobFate::Deleted
    } else {
        BlobFate::Missing
    };
    if !dry_run {
        crate::io::write_atomic(&path, &kept)?;
        if fate == BlobFate::Deleted {
            if let Some(p) = &blob_file {
                std::fs::remove_file(p)?;
            }
        }
    }
    Ok(ForgetObservation {
        removed: true,
        sha256: Some(sha),
        blob: Some(fate),
    })
}

/// Where a capture was stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// A live daemon stored it.
    Daemon,
    /// This process stored it.
    Local,
}

impl Via {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Daemon => "daemon",
            Self::Local => "local",
        }
    }
}

/// Store `body` for the project at `root`: through a live daemon when one
/// answers, otherwise in this process. Either way the same [`capture`] runs
/// and no writer lock is taken, so parallel captures all land. A daemon that
/// cannot be reached or refuses the project falls back to a local write;
/// the reason goes to `notes` so a caller can show it.
pub async fn send_or_store(
    root: &AgentRoot,
    body: CaptureBody,
    notes: &mut Vec<String>,
) -> Result<(Observation, Via), CaptureError> {
    match via_daemon(root, &body).await {
        Some(Ok(obs)) => return Ok((obs, Via::Daemon)),
        Some(Err(e)) => notes.push(format!(
            "daemon did not store the capture ({e}); storing it here"
        )),
        None => {}
    }
    capture(root, body.into(), Utc::now()).map(|o| (o, Via::Local))
}

fn agent_root_header(root: &AgentRoot) -> String {
    std::fs::canonicalize(root.project_root())
        .unwrap_or_else(|_| root.project_root().to_path_buf())
        .to_string_lossy()
        .into_owned()
}

#[cfg(unix)]
async fn via_daemon(
    root: &AgentRoot,
    body: &CaptureBody,
) -> Option<Result<Observation, crate::memory_store::MemoryStoreError>> {
    let sock = crate::daemon_client::resolve_daemon_socket().ok()?;
    drop(tokio::net::UnixStream::connect(&sock).await.ok()?);
    let store = crate::memory_store::DaemonStore::uds(
        sock,
        agent_root_header(root),
        crate::launcher::Launcher::from_env(),
    );
    Some(store.capture(body).await)
}

#[cfg(not(unix))]
async fn via_daemon(
    root: &AgentRoot,
    body: &CaptureBody,
) -> Option<Result<Observation, crate::memory_store::MemoryStoreError>> {
    use crate::daemon_client::{read_auth_token, resolve_daemon_tcp, tcp_endpoint_is_live};
    let endpoint = resolve_daemon_tcp().ok()?;
    let home = crate::layout::home_dir()?;
    let token =
        read_auth_token(&crate::layout::DaemonHome::new(home.join(".agent")).auth_json()).ok()?;
    if !tcp_endpoint_is_live(&endpoint) {
        return None;
    }
    let store = crate::memory_store::DaemonStore::tcp(
        endpoint,
        token,
        agent_root_header(root),
        crate::launcher::Launcher::from_env(),
    );
    Some(store.capture(body).await)
}

#[cfg(test)]
#[path = "captures_tests.rs"]
mod tests;

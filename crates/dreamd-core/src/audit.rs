//! The audit bundle (DMD-144): one folder an auditor can check offline.
//!
//! [`export`] copies a store's five provenance files (`ledger.jsonl`,
//! `roots.jsonl`, `removals.jsonl`, `labels.jsonl`, `review.jsonl`), any
//! forget receipts the owner names,
//! and a `README.txt` into a new folder, and writes `MANIFEST.json` last:
//! the size, line count and SHA-256 of every other file, signed with the
//! provenance key. [`check`] verifies the manifest and every file it lists.
//! `dreamd verify --bundle` runs [`check`] and then the store and receipt
//! checks of `dreamd verify --store` on the bundle's copies.
//!
//! The bundle holds ids, hashes and signatures: event ids, lesson ids and
//! `skill_action` cluster keys from the ledger, never an event's text, a
//! lesson body, or any file under `episodic/` or `semantic/`. The label
//! lines (DMD-252) add each event's label evidence: its channel, label, the
//! harness the caller claimed, and the peer pid where one was seen. The
//! review decisions (DMD-129) add lesson ids, body hashes, labels and the
//! threshold in force, never a lesson body.
//!
//! The export reads only. It takes no writer lock and stores no new root, so
//! it runs while a daemon is live. The five files only grow, so it reads
//! them in the order `review.jsonl`, `labels.jsonl`, `removals.jsonl`,
//! `roots.jsonl`, `ledger.jsonl`, cuts each at its last complete line, and
//! then drops any stored root at the end of `roots.jsonl` that covers more
//! of `review.jsonl`, `labels.jsonl` or `removals.jsonl` than was read (an append or a forget
//! that landed between the reads). Every root it keeps covers bytes
//! the copy holds, and every removal record it keeps has the root its forget
//! stored before the record. The format is in `docs/provenance.md`, "Audit
//! bundle".

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::labels::LABELS_FILE_NAME;
use crate::provenance::{
    self, sha256_hex, ProvenanceFiles, RemovalLine, StoredRootLine, LEDGER_FILE_NAME,
    REMOVALS_FILE_NAME, ROOTS_FILE_NAME,
};
use crate::review::REVIEW_FILE_NAME;
use crate::signing::{key_id, ProvenanceKey, Signature};

/// `schema_version` of `MANIFEST.json`.
pub const BUNDLE_SCHEMA_VERSION: &str = "audit-bundle/1.0";

/// The manifest's file name in the bundle.
pub const MANIFEST_FILE_NAME: &str = "MANIFEST.json";

/// The auditor's instructions, listed in the manifest like the data files.
pub const README_FILE_NAME: &str = "README.txt";

/// The folder in the bundle that holds the forget receipts the owner named.
pub const RECEIPTS_DIR: &str = "receipts";

/// One file the manifest lists. Field order is the key order on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    /// Relative to the bundle, with `/` between parts.
    pub path: String,
    pub bytes: u64,
    /// The count of `\n` in the file.
    pub lines: u64,
    /// SHA-256 of the file's bytes, 64 lowercase hex.
    pub sha256: String,
}

/// `MANIFEST.json`. Field order is the key order on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// [`BUNDLE_SCHEMA_VERSION`].
    pub schema_version: String,
    /// When the bundle was written, RFC 3339 UTC to the second.
    pub created_at: String,
    /// The dreamd version that wrote it.
    pub dreamd_version: String,
    /// Every file in the bundle but the manifest, in path order.
    pub files: Vec<FileEntry>,
    /// `root` of the last stored root in the bundle's `roots.jsonl`, or
    /// `null` when it holds none.
    pub newest_root: Option<String>,
    /// Ledger lines after the ones the newest stored root covers: in the
    /// bundle, but under no signed root yet.
    pub uncovered_ledger_lines: u64,
    /// [`crate::signing::key_id`] of every key that signed a stored root, a removal
    /// record or a receipt in the bundle, in the order first seen.
    pub key_ids: Vec<String>,
    /// The provenance key's signature over [`Self::signed_bytes`]. Absent
    /// when the key could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<Signature>,
}

impl Manifest {
    /// The bytes the signature covers: the manifest's compact JSON without
    /// `signature` and without the trailing newline.
    #[must_use]
    pub fn signed_bytes(&self) -> Vec<u8> {
        let unsigned = Self {
            signature: None,
            ..self.clone()
        };
        serde_json::to_vec(&unsigned).expect("manifest serializes")
    }

    /// The manifest as written: compact JSON and one `\n`.
    #[must_use]
    pub fn to_line(&self) -> Vec<u8> {
        let mut out = serde_json::to_vec(self).expect("manifest serializes");
        out.push(b'\n');
        out
    }
}

/// Why [`export`] wrote no bundle.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    /// The store has no `ledger.jsonl` and no `roots.jsonl`: nothing has
    /// been recorded yet.
    #[error("the store has no provenance ledger or stored roots yet; run a dream cycle first")]
    NothingToExport,
    /// `--out` names a file, or a folder that is not empty.
    #[error("{0} exists and is not an empty folder; name a new folder")]
    OutNotEmpty(PathBuf),
    /// A `--receipt` file is not a forget receipt.
    #[error("{0} is not a forget receipt (its schema_version is not forget-receipt/...)")]
    NotAReceipt(PathBuf),
    /// Two `--receipt` files share a file name.
    #[error("two receipts are named {0}; rename one")]
    DuplicateReceipt(String),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> ExportError + '_ {
    move |source| ExportError::Io {
        path: path.to_owned(),
        source,
    }
}

/// What [`export`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSummary {
    pub manifest: Manifest,
    pub ledger_lines: u64,
    pub stored_roots: u64,
    pub removals: u64,
    /// Label lines copied (DMD-252).
    pub labels: u64,
    /// Review decisions copied (DMD-129).
    pub review: u64,
    pub receipts: u64,
    /// Stored roots left out because they were stored while the export read
    /// the files (see the module docs).
    pub roots_dropped: u64,
}

/// A consistent copy of the four files, read without a lock.
struct Snapshot {
    ledger: Vec<u8>,
    roots: Vec<u8>,
    removals: Vec<u8>,
    labels: Vec<u8>,
    review: Vec<u8>,
    roots_dropped: u64,
}

/// The bytes up to and including the last `\n`.
fn complete_lines(mut bytes: Vec<u8>) -> Vec<u8> {
    let keep = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    bytes.truncate(keep);
    bytes
}

fn count_lines(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|b| **b == b'\n').count() as u64
}

fn snapshot(files: &ProvenanceFiles) -> Result<Snapshot, ExportError> {
    // Order matters: each file is read after every file whose lines can
    // name its bytes (a stored root covers the ledger, the removals and the
    // label lines; a removal record names a root stored before it).
    let review =
        complete_lines(provenance::read_or_empty(&files.review).map_err(io_at(&files.review))?);
    let labels =
        complete_lines(provenance::read_or_empty(&files.labels).map_err(io_at(&files.labels))?);
    let removals =
        complete_lines(provenance::read_or_empty(&files.removals).map_err(io_at(&files.removals))?);
    let roots_raw =
        complete_lines(provenance::read_or_empty(&files.roots).map_err(io_at(&files.roots))?);
    let ledger =
        complete_lines(provenance::read_or_empty(&files.ledger).map_err(io_at(&files.ledger))?);

    // Cut roots.jsonl before the first stored root that covers more than
    // was read. Covered lengths only grow, so every later line does too.
    let mut keep = 0usize;
    let mut dropped = 0u64;
    let mut cut = false;
    for raw in roots_raw.split_inclusive(|b| *b == b'\n') {
        if !cut {
            if let Ok(line) = serde_json::from_slice::<StoredRootLine>(raw) {
                cut = line.removals_bytes.unwrap_or(0) > removals.len() as u64
                    || line.labels_bytes.unwrap_or(0) > labels.len() as u64
                    || line.review_bytes.unwrap_or(0) > review.len() as u64
                    || line.ledger_bytes > ledger.len() as u64;
            }
        }
        if cut {
            dropped += 1;
        } else {
            keep += raw.len();
        }
    }
    let mut roots = roots_raw;
    roots.truncate(keep);
    Ok(Snapshot {
        ledger,
        roots,
        removals,
        labels,
        review,
        roots_dropped: dropped,
    })
}

/// The instructions written to `README.txt`.
fn readme(manifest_created_at: &str, version: &str) -> String {
    format!(
        "dreamd audit bundle ({BUNDLE_SCHEMA_VERSION})\n\
         Written {manifest_created_at} by dreamd {version}.\n\
         \n\
         This folder is a copy of one dreamd store's provenance record: the\n\
         ledger of what each memory was built from, the stored roots that\n\
         commit to it, the removal record of every forget, the trust label\n\
         evidence of each event, the lesson review decisions, and any forget\n\
         receipts the owner added. It holds ids, hashes, signatures and\n\
         label evidence (the channel each event came through and the\n\
         harness name the caller claimed), not memory content.\n\
         MANIFEST.json lists every other file with its size\n\
         and SHA-256 and is signed with the owner's provenance key.\n\
         \n\
         To check it, with no network:\n\
         \n\
         1. Get dreamd {version} (or later) from\n\
         \x20  https://github.com/botzrDev/dreamd/releases and check the download\n\
         \x20  against that release's SHA256SUMS file.\n\
         2. In this folder, run:\n\
         \n\
         \x20  dreamd verify --bundle . --key <the owner's public key>\n\
         \n\
         \x20  Ask the owner for their public key through a channel you trust.\n\
         \x20  Without --key, any valid signature passes and the key ids are\n\
         \x20  printed. The last line is `verify: ok` or `verify: <n> fault(s)`,\n\
         \x20  and each fault names the file and line that failed.\n\
         \n\
         What a passing check shows: the files are the ones the manifest lists,\n\
         unchanged since the owner signed it, and every stored root, removal\n\
         record and covered label line in them is intact and signed. A label\n\
         says which channel a memory came through, not that it is true.\n\
         \n\
         What it does not show:\n\
         - That a removed memory is gone from every copy. A removal record says\n\
         \x20 a forget ran; the forget receipt lists what it could not clear.\n\
         - That the key holder was honest. The owner can rewrite the store and\n\
         \x20 sign it again, labels included. A bundle or receipt you kept from\n\
         \x20 earlier is the outside check: its roots must still be in a later\n\
         \x20 bundle.\n\
         - That this is the newest record. It is the record as of the time above.\n\
         \n\
         The format is in docs/provenance.md, \"Audit bundle\".\n"
    )
}

/// Write the audit bundle for the store at `files` into `out`, a folder
/// that must not exist or must be empty. `receipts` are forget receipt
/// files to include. `key`, when given, signs the manifest.
pub fn export(
    files: &ProvenanceFiles,
    out: &Path,
    receipts: &[PathBuf],
    key: Option<&ProvenanceKey>,
    now_sec: i64,
) -> Result<ExportSummary, ExportError> {
    if !files.ledger.exists() && !files.roots.exists() {
        return Err(ExportError::NothingToExport);
    }
    match fs::read_dir(out) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(ExportError::OutNotEmpty(out.to_owned()));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(ExportError::OutNotEmpty(out.to_owned())),
    }

    // Read and check the receipts before writing anything.
    let mut receipt_files: Vec<(String, Vec<u8>)> = Vec::new();
    for path in receipts {
        let bytes = fs::read(path).map_err(io_at(path))?;
        let schema = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|v| v.get("schema_version")?.as_str().map(str::to_owned))
            .unwrap_or_default();
        if !schema.starts_with("forget-receipt/") {
            return Err(ExportError::NotAReceipt(path.clone()));
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| ExportError::NotAReceipt(path.clone()))?
            .to_owned();
        if receipt_files.iter().any(|(n, _)| *n == name) {
            return Err(ExportError::DuplicateReceipt(name));
        }
        receipt_files.push((name, bytes));
    }

    let snap = snapshot(files)?;
    let created_at = chrono::DateTime::from_timestamp(now_sec, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let version = env!("CARGO_PKG_VERSION");

    let mut contents: Vec<(String, Vec<u8>)> = vec![
        (LABELS_FILE_NAME.to_owned(), snap.labels.clone()),
        (LEDGER_FILE_NAME.to_owned(), snap.ledger.clone()),
        (
            README_FILE_NAME.to_owned(),
            readme(&created_at, version).into_bytes(),
        ),
        (REMOVALS_FILE_NAME.to_owned(), snap.removals.clone()),
        (REVIEW_FILE_NAME.to_owned(), snap.review.clone()),
        (ROOTS_FILE_NAME.to_owned(), snap.roots.clone()),
    ];
    for (name, bytes) in &receipt_files {
        contents.push((format!("{RECEIPTS_DIR}/{name}"), bytes.clone()));
    }
    contents.sort_by(|a, b| a.0.cmp(&b.0));

    // Keys, in the order first seen: stored roots, removal records, receipts.
    let (stored, _) = provenance::parse_stored_roots(&snap.roots);
    let mut key_ids: Vec<String> = Vec::new();
    let mut note = |pk: &str| {
        let id = key_id(pk);
        if !key_ids.contains(&id) {
            key_ids.push(id);
        }
    };
    for (_, line) in &stored {
        if let Some(sig) = &line.signature {
            note(&sig.public_key);
        }
    }
    let mut removals = 0u64;
    for raw in snap.removals.split(|b| *b == b'\n') {
        if let Ok(rec) = serde_json::from_slice::<RemovalLine>(raw) {
            removals += 1;
            if let Some(sig) = &rec.signature {
                note(&sig.public_key);
            }
        }
    }
    for (_, bytes) in &receipt_files {
        if let Some(pk) = serde_json::from_slice::<serde_json::Value>(bytes)
            .ok()
            .and_then(|v| {
                v.pointer("/signature/public_key")?
                    .as_str()
                    .map(str::to_owned)
            })
        {
            note(&pk);
        }
    }

    let newest = stored.last().map(|(_, l)| l);
    let ledger_lines = count_lines(&snap.ledger);
    let mut manifest = Manifest {
        schema_version: BUNDLE_SCHEMA_VERSION.to_owned(),
        created_at,
        dreamd_version: version.to_owned(),
        files: contents
            .iter()
            .map(|(path, bytes)| FileEntry {
                path: path.clone(),
                bytes: bytes.len() as u64,
                lines: count_lines(bytes),
                sha256: sha256_hex(bytes),
            })
            .collect(),
        newest_root: newest.map(|l| l.root.clone()),
        uncovered_ledger_lines: ledger_lines
            - newest.map_or(0, |l| l.ledger_lines.min(ledger_lines)),
        key_ids,
        signature: None,
    };
    if let Some(key) = key {
        manifest.signature = Some(key.sign(&manifest.signed_bytes()));
    }

    fs::create_dir_all(out).map_err(io_at(out))?;
    if !receipt_files.is_empty() {
        let dir = out.join(RECEIPTS_DIR);
        fs::create_dir(&dir).map_err(io_at(&dir))?;
    }
    for (path, bytes) in &contents {
        let dest = out.join(path);
        fs::write(&dest, bytes).map_err(io_at(&dest))?;
    }
    // The manifest last: a bundle without one is visibly incomplete.
    let dest = out.join(MANIFEST_FILE_NAME);
    fs::write(&dest, manifest.to_line()).map_err(io_at(&dest))?;

    Ok(ExportSummary {
        ledger_lines,
        stored_roots: stored.len() as u64,
        removals,
        labels: count_lines(&snap.labels),
        review: count_lines(&snap.review),
        receipts: receipt_files.len() as u64,
        roots_dropped: snap.roots_dropped,
        manifest,
    })
}

/// Why [`check`] flagged the bundle or one of its files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleFault {
    /// No `MANIFEST.json`, or it cannot be read.
    NoManifest,
    /// `MANIFEST.json` does not parse as an `audit-bundle/1.0` manifest.
    WrongSchema,
    /// The manifest has no signature.
    UnsignedManifest,
    /// The manifest's signature does not verify over it.
    BadSignature,
    /// A listed path is absolute, leaves the bundle, or is listed twice.
    BadPath,
    /// A listed file is not in the bundle.
    MissingFile,
    /// A listed file's size or SHA-256 differs from the manifest.
    FileChanged,
    /// A file in the bundle that the manifest does not list.
    UnlistedFile,
}

impl BundleFault {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoManifest => "no_manifest",
            Self::WrongSchema => "wrong_schema",
            Self::UnsignedManifest => "unsigned_manifest",
            Self::BadSignature => "bad_signature",
            Self::BadPath => "bad_path",
            Self::MissingFile => "missing_file",
            Self::FileChanged => "file_changed",
            Self::UnlistedFile => "unlisted_file",
        }
    }
}

/// Result of [`check`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BundleReport {
    /// The manifest, when it parsed.
    pub manifest: Option<Manifest>,
    /// `(fault, path)`: the path is the file's bundle path, or empty for the
    /// manifest itself. Manifest faults first, then files in path order.
    pub faults: Vec<(BundleFault, String)>,
    /// The listed receipts that are in the bundle, as full paths.
    pub receipts: Vec<PathBuf>,
}

/// Is `path` a plain relative path inside the bundle?
fn is_inside(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// Every regular file under `dir`, as `/`-joined paths relative to it.
fn walk(dir: &Path, prefix: &str, out: &mut BTreeSet<String>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if entry.file_type()?.is_dir() {
            walk(&entry.path(), &rel, out)?;
        } else {
            out.insert(rel);
        }
    }
    Ok(())
}

/// Check the bundle at `dir`: the manifest's schema and signature, and that
/// the folder holds exactly the files it lists, each with its listed size
/// and SHA-256. Read-only. The store checks on the copied files are
/// [`provenance::verify_roots_in`], [`provenance::verify_removals_in`] and
/// [`crate::labels::verify_labels_in`].
pub fn check(dir: &Path) -> io::Result<BundleReport> {
    let mut report = BundleReport::default();
    let Ok(raw) = fs::read(dir.join(MANIFEST_FILE_NAME)) else {
        report.faults.push((BundleFault::NoManifest, String::new()));
        return Ok(report);
    };
    let manifest = match serde_json::from_slice::<Manifest>(&raw) {
        Ok(m) if m.schema_version == BUNDLE_SCHEMA_VERSION => m,
        _ => {
            report
                .faults
                .push((BundleFault::WrongSchema, String::new()));
            return Ok(report);
        }
    };
    match &manifest.signature {
        None => report
            .faults
            .push((BundleFault::UnsignedManifest, String::new())),
        Some(sig) if !sig.verifies(&manifest.signed_bytes()) => {
            report
                .faults
                .push((BundleFault::BadSignature, String::new()));
        }
        Some(_) => {}
    }

    let mut on_disk = BTreeSet::new();
    walk(dir, "", &mut on_disk)?;
    on_disk.remove(MANIFEST_FILE_NAME);
    let mut listed = BTreeSet::new();
    let mut file_faults = Vec::new();
    for entry in &manifest.files {
        if !is_inside(&entry.path)
            || entry.path == MANIFEST_FILE_NAME
            || !listed.insert(entry.path.clone())
        {
            file_faults.push((BundleFault::BadPath, entry.path.clone()));
            continue;
        }
        let full = dir.join(&entry.path);
        match fs::read(&full) {
            Ok(bytes) => {
                if bytes.len() as u64 != entry.bytes || sha256_hex(&bytes) != entry.sha256 {
                    file_faults.push((BundleFault::FileChanged, entry.path.clone()));
                } else if entry.path.starts_with(&format!("{RECEIPTS_DIR}/")) {
                    report.receipts.push(full);
                }
            }
            Err(_) => file_faults.push((BundleFault::MissingFile, entry.path.clone())),
        }
    }
    for path in on_disk.difference(&listed) {
        file_faults.push((BundleFault::UnlistedFile, path.clone()));
    }
    file_faults.sort_by(|a, b| a.1.cmp(&b.1));
    report.faults.extend(file_faults);
    report.manifest = Some(manifest);
    Ok(report)
}

#[cfg(test)]
mod tests;

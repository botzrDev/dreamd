//! `dreamd verify [--store DIR] [--key HEX]... [FILE]...`: check proofs,
//! forget receipts and a copy of a store's provenance files, offline
//! (DMD-128).
//!
//! Read only, and it needs no project, no daemon and no key file: every
//! signature carries its own public key. Label lines (DMD-252) carry no
//! signature: each signed stored root covers them by length and SHA-256, and
//! each line must parse with the rank of its label. Each FILE is a
//! `provenance-proof/1.0` file from `dreamd proof` or a forget receipt from
//! `dreamd forget --proof`. `--store` checks `ledger.jsonl`, `roots.jsonl`,
//! `removals.jsonl`, `labels.jsonl` and `review.jsonl` (DMD-129) against each other, as `dreamd doctor --provenance`
//! does, and ties each FILE to them: a proof's stored root must be a line of
//! `roots.jsonl`, and a receipt must match a removal record. `--key` names
//! the public keys to trust; a signature by any other key is a fault.
//!
//! `--bundle` checks an audit bundle from `dreamd audit export` (DMD-144):
//! its signed `MANIFEST.json` and every file it lists, then the `--store`
//! checks on the bundle's copies and the receipt checks on its receipts.
//!
//! Output is one line per check on stdout, then `verify: ok` or
//! `verify: <n> fault(s)`. The lines are in `docs/provenance.md`,
//! "dreamd verify".

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use dreamd_core::audit;
use dreamd_core::labels;
use dreamd_core::proof::{self, Proof};
use dreamd_core::provenance::{
    self, parse_stored_roots, sha256_hex, ProvenanceFiles, RemovalsReport, StoredRootLine,
};
use dreamd_core::signing::{self, key_id, Check};

/// A usage error: nothing was checked. Exit 2.
#[derive(Debug)]
pub enum VerifyUsage {
    /// Neither a FILE, `--store` nor `--bundle`.
    NothingToCheck,
    /// A `--key` is not 64 lowercase hex.
    BadKey(String),
    /// `--store` holds none of the provenance files.
    NoStore(PathBuf),
    /// `--bundle` is not a folder.
    NoBundle(PathBuf),
}

impl std::fmt::Display for VerifyUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NothingToCheck => write!(
                f,
                "give a proof or receipt file, --store <DIR> or --bundle <DIR>"
            ),
            Self::BadKey(k) => write!(
                f,
                "--key {k:?} is not a 64-character lowercase hex public key"
            ),
            Self::NoStore(d) => write!(
                f,
                "no ledger.jsonl or roots.jsonl in {} (or its .agent/.dreamd/provenance/)",
                d.display()
            ),
            Self::NoBundle(d) => write!(f, "{} is not a folder", d.display()),
        }
    }
}

/// Why the run stopped.
#[derive(Debug)]
pub enum VerifyError {
    Usage(VerifyUsage),
    /// Writing the output, or reading the store, failed. Exit 1.
    Io(io::Error),
}

impl From<io::Error> for VerifyError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Usage(u) => write!(f, "{u}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for VerifyError {}

/// The provenance folder `--store DIR` names: a project (`DIR/.agent/`), an
/// `.agent/` folder, or a folder holding the three files themselves.
pub fn resolve_store(dir: &Path) -> Option<PathBuf> {
    [
        dir.join(".agent/.dreamd/provenance"),
        dir.join(".dreamd/provenance"),
        dir.to_path_buf(),
    ]
    .into_iter()
    .find(|d| {
        d.join(provenance::LEDGER_FILE_NAME).is_file()
            || d.join(provenance::ROOTS_FILE_NAME).is_file()
    })
}

/// What the store holds, for tying files to it.
struct Store {
    roots: Vec<StoredRootLine>,
    removals: RemovalsReport,
}

/// The running tally and the output.
struct Run<'a, W: Write> {
    out: &'a mut W,
    keys: &'a [String],
    faults: u64,
    seen_keys: Vec<String>,
}

impl<W: Write> Run<'_, W> {
    fn fault(&mut self, item: &str, reason: &str, extra: &str) -> io::Result<()> {
        self.faults += 1;
        writeln!(self.out, "verify: fault {item} reason={reason}{extra}")
    }

    /// Note a key that signed something, and fault it when keys are pinned
    /// and it is not one of them.
    fn signed_by(&mut self, item: &str, loc: &str, public_key: &str) -> io::Result<()> {
        let id = key_id(public_key);
        if !self.seen_keys.contains(&id) {
            self.seen_keys.push(id.clone());
        }
        if !self.keys.is_empty() && !self.keys.iter().any(|k| k == public_key) {
            self.fault(item, "untrusted_key", &format!("{loc} key={id}"))?;
        }
        Ok(())
    }
}

/// Check every file, and the store if given. `Ok(true)` when nothing was
/// flagged.
pub fn run(
    files: &[PathBuf],
    store: Option<&Path>,
    bundle: Option<&Path>,
    keys: &[String],
    out: &mut impl Write,
) -> Result<bool, VerifyError> {
    if files.is_empty() && store.is_none() && bundle.is_none() {
        return Err(VerifyError::Usage(VerifyUsage::NothingToCheck));
    }
    if let Some(bad) = keys.iter().find(|k| {
        k.len() != 64
            || !k
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) {
        return Err(VerifyError::Usage(VerifyUsage::BadKey(bad.clone())));
    }
    if let Some(dir) = bundle {
        if !dir.is_dir() {
            return Err(VerifyError::Usage(VerifyUsage::NoBundle(dir.to_owned())));
        }
    }
    let store_dir = match store {
        Some(dir) => Some(
            resolve_store(dir)
                .ok_or_else(|| VerifyError::Usage(VerifyUsage::NoStore(dir.to_owned())))?,
        ),
        None => None,
    };

    let mut run = Run {
        out,
        keys,
        faults: 0,
        seen_keys: Vec::new(),
    };
    let mut files = files.to_vec();
    let store = match (&store_dir, bundle) {
        (Some(dir), _) => Some(check_store(&mut run, dir)?),
        (None, Some(dir)) => {
            files.extend(check_bundle(&mut run, dir)?);
            Some(check_store(&mut run, dir)?)
        }
        (None, None) => None,
    };
    for file in &files {
        check_file(&mut run, file, store.as_ref())?;
    }

    if run.keys.is_empty() && !run.seen_keys.is_empty() {
        writeln!(
            run.out,
            "verify: keys={} (not pinned; pass --key <public key> to require one)",
            run.seen_keys.join(",")
        )?;
    } else if !run.seen_keys.is_empty() {
        writeln!(
            run.out,
            "verify: keys={} pinned={}",
            run.seen_keys.join(","),
            run.keys.len()
        )?;
    }
    if run.faults == 0 {
        writeln!(run.out, "verify: ok")?;
    } else {
        writeln!(run.out, "verify: {} fault(s)", run.faults)?;
    }
    Ok(run.faults == 0)
}

/// Check the bundle's manifest and files, and return its receipts.
fn check_bundle(run: &mut Run<'_, impl Write>, dir: &Path) -> Result<Vec<PathBuf>, VerifyError> {
    let report = audit::check(dir)?;
    match &report.manifest {
        Some(m) => writeln!(
            run.out,
            "verify: bundle={} created_at={} dreamd_version={} files={} newest_root={} uncovered_ledger_lines={}",
            dir.display(),
            m.created_at,
            m.dreamd_version,
            m.files.len(),
            m.newest_root.as_deref().unwrap_or("none"),
            m.uncovered_ledger_lines
        )?,
        None => writeln!(run.out, "verify: bundle={}", dir.display())?,
    }
    for (fault, path) in &report.faults {
        let extra = if path.is_empty() {
            format!(" file={}", audit::MANIFEST_FILE_NAME)
        } else {
            format!(" file={path}")
        };
        run.fault("bundle", fault.as_str(), &extra)?;
    }
    if let Some(sig) = report.manifest.as_ref().and_then(|m| m.signature.as_ref()) {
        run.signed_by(
            "bundle",
            &format!(" file={}", audit::MANIFEST_FILE_NAME),
            &sig.public_key,
        )?;
    }
    Ok(report.receipts)
}

fn check_store(run: &mut Run<'_, impl Write>, dir: &Path) -> Result<Store, VerifyError> {
    let files = ProvenanceFiles::in_dir(dir);
    let roots = provenance::verify_roots_in(&files).map_err(store_io)?;
    let removals = provenance::verify_removals_in(&files).map_err(store_io)?;
    let labels = labels::verify_labels_in(&files.labels)
        .map_err(|e| VerifyError::Io(io::Error::other(e.to_string())))?;
    // DMD-129: the review decisions, unsigned like label lines and covered
    // by the stored roots the same way.
    let review = match std::fs::read(&files.review) {
        Ok(b) => dreamd_core::review::ReviewState::from_bytes(&b),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Default::default(),
        Err(e) => return Err(e.into()),
    };
    let history = match std::fs::read(&files.roots) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let stored: Vec<(u64, StoredRootLine)> = parse_stored_roots(&history).0;

    writeln!(
        run.out,
        "verify: store={} stored_roots={} signed_roots={} removals={} labels={} review={}",
        dir.display(),
        roots.stored,
        roots.signed,
        removals.records.len(),
        labels.entries.len(),
        review.lines - review.corrupt_lines.len() as u64
    )?;
    for line in &roots.corrupt_lines {
        run.fault(
            "store",
            "corrupt_stored_root",
            &format!(" roots_line={line}"),
        )?;
    }
    for f in &roots.faults {
        run.fault(
            "store",
            f.reason.as_str(),
            &format!(" roots_line={} at={}", f.line, f.stored.at),
        )?;
    }
    for line in &removals.corrupt_lines {
        run.fault(
            "store",
            "corrupt_removal",
            &format!(" removals_line={line}"),
        )?;
    }
    for (line, f) in &removals.faults {
        run.fault("store", f.as_str(), &format!(" removals_line={line}"))?;
    }
    for line in &labels.corrupt_lines {
        run.fault("store", "corrupt_label", &format!(" labels_line={line}"))?;
    }
    for line in &review.corrupt_lines {
        run.fault("store", "corrupt_review", &format!(" review_line={line}"))?;
    }
    for (line, entry) in &stored {
        if let Some(sig) = &entry.signature {
            run.signed_by("store", &format!(" roots_line={line}"), &sig.public_key)?;
        }
    }
    for entry in &removals.records {
        if let Some(sig) = &entry.record.signature {
            run.signed_by(
                "store",
                &format!(" removals_line={}", entry.line),
                &sig.public_key,
            )?;
        }
    }
    Ok(Store {
        roots: stored.into_iter().map(|(_, l)| l).collect(),
        removals,
    })
}

fn store_io(e: provenance::ProvenanceError) -> VerifyError {
    VerifyError::Io(io::Error::other(e.to_string()))
}

fn check_file(
    run: &mut Run<'_, impl Write>,
    file: &Path,
    store: Option<&Store>,
) -> Result<(), VerifyError> {
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) => {
            run.fault(&format!("file={}", file.display()), "unreadable", "")?;
            writeln!(run.out, "verify: note file={} error={e}", file.display())?;
            return Ok(());
        }
    };
    let schema = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|v| v.get("schema_version")?.as_str().map(str::to_owned))
        .unwrap_or_default();
    if schema == proof::PROOF_SCHEMA_VERSION {
        check_proof(run, file, &bytes, store)?;
    } else if schema.starts_with("forget-receipt/") {
        check_receipt(run, file, &bytes, store)?;
    } else {
        run.fault(&format!("file={}", file.display()), "unknown_file", "")?;
    }
    Ok(())
}

fn check_proof(
    run: &mut Run<'_, impl Write>,
    file: &Path,
    bytes: &[u8],
    store: Option<&Store>,
) -> io::Result<()> {
    let item = format!("proof={}", file.display());
    let parsed: Proof = match serde_json::from_slice(bytes) {
        Ok(p) => p,
        Err(_) => return run.fault(&item, "corrupt", ""),
    };
    let before = run.faults;
    let public_key = match proof::check(&parsed) {
        Ok(k) => k,
        Err(f) => return run.fault(&item, f.as_str(), &format!(" event={}", parsed.event_id)),
    };
    run.signed_by(&item, "", &public_key)?;
    if let Some(store) = store {
        if !store.roots.contains(&parsed.stored_root) {
            run.fault(
                &item,
                "root_not_in_store",
                &format!(" at={}", parsed.stored_root.at),
            )?;
        }
    }
    if run.faults != before {
        return Ok(());
    }
    writeln!(
        run.out,
        "verify: ok proof={} event={} root={} at={} key={}",
        file.display(),
        parsed.event_id,
        parsed.stored_root.root,
        parsed.stored_root.at,
        key_id(&public_key)
    )
}

fn check_receipt(
    run: &mut Run<'_, impl Write>,
    file: &Path,
    bytes: &[u8],
    store: Option<&Store>,
) -> io::Result<()> {
    let item = format!("receipt={}", file.display());
    let before = run.faults;
    let value: serde_json::Value = serde_json::from_slice(bytes).unwrap_or_default();
    let event = value
        .get("event_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    match signing::check_object(bytes) {
        Check::Unsigned => return run.fault(&item, "unsigned", &format!(" event={event}")),
        Check::Invalid { .. } => {
            return run.fault(&item, "bad_signature", &format!(" event={event}"))
        }
        Check::Valid { .. } => {}
    }
    let public_key = value
        .pointer("/signature/public_key")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    run.signed_by(&item, "", &public_key)?;
    let mut record = String::new();
    if let Some(store) = store {
        let sha = sha256_hex(bytes);
        match store
            .removals
            .records
            .iter()
            .find(|r| r.record.receipt_sha256 == sha)
        {
            Some(r) if r.record.event_id == event => {
                record = format!(" removals_line={}", r.line);
            }
            Some(r) => {
                run.fault(
                    &item,
                    "record_event_mismatch",
                    &format!(" removals_line={}", r.line),
                )?;
            }
            None => run.fault(&item, "no_removal_record", &format!(" event={event}"))?,
        }
    }
    if run.faults != before {
        return Ok(());
    }
    writeln!(
        run.out,
        "verify: ok receipt={} event={} root={} key={}{record}",
        file.display(),
        event,
        value.get("root").and_then(|v| v.as_str()).unwrap_or(""),
        key_id(&public_key)
    )
}

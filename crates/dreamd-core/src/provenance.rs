//! Provenance edge recording (BZR-155) in the `provenance/1.0` format that
//! `docs/provenance.md` specifies (BZR-154).
//!
//! One append-only file: `<project>/.agent/.dreamd/provenance/ledger.jsonl`.
//! Each line is one edge, compact JSON with keys in the order
//! `schema_version`, `kind`, `from`, `to`, and one trailing `\n`.
//!
//! Every edge goes through one [`Ledger`] per process and project (BZR-1236).
//! `WriterLock::acquire` builds it, after cutting a torn final line, and the
//! lock token carries it. Its callers:
//!
//! - the dream cycle and `dreamd forget`: their plan lists the
//!   `lesson_citation` and `recurrence` edges ([`lesson_edges`]), the redo WAL
//!   carries them, and `wal::roll_forward` appends them after the renames;
//! - the indexer's persist step, after `writer.commit()` and before the
//!   watermark (`index_doc` edges for every id that commit covered).
//!
//! The appender opens the file with `O_APPEND` on its first edge and
//! serializes appends behind a mutex, so the coordinator and the indexer can
//! append at the same time. It reads the file's triples once, at that first
//! edge, and keeps them in memory (BZR-1243).
//!
//! The learn path never opens the ledger. The reserved vector kind in the
//! format has no variant here: the format forbids writing it. `dreamd forget
//! --proof` writes a forget receipt (BZR-151); the membership proof is
//! [`crate::proof`] (DMD-128).
//!
//! [`verify`] (BZR-148) is read-only: it recomputes the Merkle root from the
//! good lines and reports orphans, missing edges, and corrupt lines. It does
//! not rewrite the ledger; the format forbids that.
//!
//! Stored roots (DMD-125): every dream cycle or `dreamd forget` commit ends
//! with [`Ledger::record_root`], which appends one line to
//! `provenance/roots.jsonl`: the ledger's byte length, line count, SHA-256 of
//! those bytes, and the Merkle root over them. [`verify_roots`] checks each
//! stored line against the ledger as it is now, so a hand edit of any line a
//! stored root covers is reported.
//!
//! Signed roots (DMD-38): a root line is `provenance-root/1.1`, the 1.0 keys
//! then a `signature` ([`crate::signing::Signature`]) by the user's
//! provenance key in `~/.agent/provenance_key.json`. When the key cannot be
//! read or created, the line is stored without `signature` and a warning is
//! logged; the commit still lands. [`verify_roots`] checks every signature
//! and reports an unsigned line after a signed one.
//!
//! Removal records (DMD-143): every `dreamd forget` that cleared anything
//! appends one signed `removal/1.0` line to `provenance/removals.jsonl` with
//! [`Ledger::record_removal`]: the time, the event id, the ledger root after
//! the forget and the SHA-256 of the forget receipt. Ids and hashes, never
//! content. Each stored root covers a prefix of that file too, so a removal
//! record that is edited or deleted after a root is stored is reported.
//! [`verify_removals`] lists the records and checks each one.
//!
//! Lesson inputs (DMD-251): every dream cycle that writes a lesson appends one
//! `lesson_input` edge per input event it used, tagged with the cycle's
//! `cycle_id` ([`LessonInput`], [`Ledger::append_inputs`]). The trust label
//! join ([`crate::trust`]) counts only the latest cycle's inputs for a
//! lesson. These lines are covered by the stored root's `ledger_sha256` but
//! are not Merkle leaves, so the root a 1.5 `dreamd verify` recomputes (it
//! skips the kind it does not know) is the root this writer stores. A
//! removal record (`removal/1.1`) also keeps the forgotten event's label, the
//! cap a lesson that cited it reads until the next cycle.
//!
//! Label lines (DMD-252): each 1.2 stored root covers a prefix of
//! `provenance/labels.jsonl` the same way it covers the removal records, and
//! [`verify_roots`] reports `labels_shorter` or `labels_changed` when a
//! covered label line was deleted or edited.
//!
//! Review decisions (DMD-129): each 1.3 stored root covers a prefix of
//! `provenance/review.jsonl` the same way, and [`verify_roots`] reports
//! `review_shorter` or `review_changed`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use dreamd_protocol::EventId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::episodic::{self, EpisodicError};
use crate::index::RecurrenceSidecar;
use crate::layout::AgentRoot;
use crate::lessons::{self, LessonsFile};
use crate::signing::{self, ProvenanceKey, Signature};
use crate::writer_lock::{StoreGuard, StoreReplaced};

/// The ledger's `schema_version` token. It is not the episodic record token
/// and not the daemon state token.
pub const PROVENANCE_SCHEMA_VERSION: &str = "provenance/1.0";

/// The `schema_version` of a stored root line in [`ROOTS_FILE_NAME`] that
/// this writer appends: the 1.2 keys plus `review_lines`, `review_bytes` and
/// `review_sha256` over `review.jsonl` (DMD-129), then an optional
/// `signature`.
pub const ROOT_SCHEMA_VERSION: &str = "provenance-root/1.3";

/// The stored root line written before DMD-129: the 1.1 keys plus the label
/// keys over `labels.jsonl` (DMD-250). Still read and checked; never written.
pub const ROOT_SCHEMA_VERSION_1_2: &str = "provenance-root/1.2";

/// The stored root line dreamd 1.4.5 to 1.5 appended: the 1.0 keys, the
/// optional removal keys, then an optional `signature` (DMD-38). Still read
/// and checked; never written.
pub const ROOT_SCHEMA_VERSION_1_1: &str = "provenance-root/1.1";

/// The unsigned stored root line that dreamd before DMD-38 appended. Still
/// read and checked; never written.
pub const ROOT_SCHEMA_VERSION_1_0: &str = "provenance-root/1.0";

/// The stored root history, beside `ledger.jsonl` in `provenance/`.
pub const ROOTS_FILE_NAME: &str = "roots.jsonl";

/// The ledger's file name under `provenance/`.
pub const LEDGER_FILE_NAME: &str = "ledger.jsonl";

/// The removal records, beside `ledger.jsonl` in `provenance/` (DMD-143).
pub const REMOVALS_FILE_NAME: &str = "removals.jsonl";

/// The `schema_version` of a removal record in [`REMOVALS_FILE_NAME`] that
/// this writer appends: the 1.0 keys plus `label` and `rank`, the forgotten
/// event's trust label at the forget (DMD-251), then an optional `signature`.
pub const REMOVAL_SCHEMA_VERSION: &str = "removal/1.1";

/// The removal record dreamd 1.4.5 to 1.5 appended: no `label` or `rank`.
/// Still read and checked; never written.
pub const REMOVAL_SCHEMA_VERSION_1_0: &str = "removal/1.0";

/// The ledger `kind` of a lesson input edge (DMD-251). Not a [`Kind`]: its
/// line carries a fifth key, `cycle_id`, and it goes through
/// [`Ledger::append_inputs`], never [`Ledger::append`].
pub const LESSON_INPUT_KIND: &str = "lesson_input";

/// One `lesson_input` edge: the dream cycle `cycle_id` used `from` (an `evt_`
/// id, or a lesson's `lsn_` id) as an input of the lesson `to` (`lsn_` +
/// exemplar id).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LessonInput {
    pub from: String,
    pub to: String,
    pub cycle_id: String,
}

/// The edge kinds this writer emits. A redo WAL carries them, so they read
/// back too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Event id → `lsn_` + lesson id; the lesson's `citations` names the event.
    LessonCitation,
    /// Event id → the same id as the Tantivy episodic document's `event_id`.
    IndexDoc,
    /// Lesson exemplar id → `skill_action` cluster key. One edge per cluster.
    Recurrence,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::LessonCitation => "lesson_citation",
            Kind::IndexDoc => "index_doc",
            Kind::Recurrence => "recurrence",
        }
    }
}

/// Errors from appending to or verifying the provenance ledger.
#[derive(Debug, thiserror::Error)]
pub enum ProvenanceError {
    /// Opening, reading, writing or syncing the ledger failed.
    #[error("provenance ledger io: {0}")]
    Io(#[from] io::Error),
    /// An edge could not be serialized as a ledger line.
    #[error("provenance ledger encode: {0}")]
    Encode(#[from] serde_json::Error),
    /// `verify` could not read the episodic log it checks edges against.
    #[error("provenance verify: episodic log: {0}")]
    Episodic(#[from] EpisodicError),
    /// The store was replaced under the writer lock (DRM-51). Nothing was
    /// written.
    #[error("{0}")]
    StoreReplaced(#[from] StoreReplaced),
}

/// Wire shape of one line. Field order is the key order on the wire.
#[derive(Serialize)]
struct EdgeLine<'a> {
    schema_version: &'static str,
    kind: Kind,
    from: &'a str,
    to: &'a str,
}

/// Wire shape of one `lesson_input` line (DMD-251): the four edge keys,
/// then `cycle_id`.
#[derive(Serialize)]
struct InputLine<'a> {
    schema_version: &'static str,
    kind: &'static str,
    from: &'a str,
    to: &'a str,
    cycle_id: &'a str,
}

/// Read side for the duplicate check. `kind` stays a string so a line of a
/// kind this writer does not emit still round-trips as a triple.
#[derive(Deserialize)]
struct ExistingLine {
    kind: String,
    from: String,
    to: String,
    #[serde(default)]
    cycle_id: Option<String>,
}

impl ExistingLine {
    fn key(&self) -> [u8; 32] {
        match &self.cycle_id {
            Some(cycle) if self.kind == LESSON_INPUT_KIND => input_key(&self.from, &self.to, cycle),
            _ => edge_key(&self.kind, &self.from, &self.to),
        }
    }
}

/// The project's provenance appender. `WriterLock::acquire` builds the only
/// one; every edge this process writes goes through it.
#[derive(Clone, Debug)]
pub struct Ledger {
    inner: Arc<LedgerInner>,
}

#[derive(Debug)]
struct LedgerInner {
    path: PathBuf,
    /// Opened on the first non-empty append.
    open: Mutex<Option<Open>>,
    /// The writer lock's guard (DRM-51). `None` only for a test ledger.
    guard: Option<StoreGuard>,
    /// Where the provenance signing key lives (DMD-38). `None` for a test
    /// ledger without a key and for a process with no home directory: its
    /// stored roots carry no signature.
    key_path: Option<PathBuf>,
}

/// The appender's fd and every triple the file holds.
#[derive(Debug)]
struct Open {
    /// Opened with `O_APPEND`.
    file: File,
    /// [`edge_key`] of every line in the file: those read at the open and
    /// those this appender wrote since.
    seen: HashSet<[u8; 32]>,
    /// Lesson-to-lesson `lesson_input` edges (DMD-251), lesson → the lessons
    /// it was built from, for the cycle check in [`Ledger::append_inputs`].
    lesson_inputs: HashMap<String, HashSet<String>>,
}

/// [`edge_key`] of a `lesson_input` line: its `cycle_id` is part of it, so
/// the same input in a later cycle is a new line.
fn input_key(from: &str, to: &str, cycle_id: &str) -> [u8; 32] {
    let mut to_cycle = String::with_capacity(to.len() + 1 + cycle_id.len());
    to_cycle.push_str(to);
    to_cycle.push('\0');
    to_cycle.push_str(cycle_id);
    edge_key(LESSON_INPUT_KIND, from, &to_cycle)
}

/// Would the edge `from` → `to` (lesson `from` is an input of lesson `to`)
/// close a cycle among `edges`? True when `from` is `to`, or `to` is
/// already an input of `from`, directly or through other lessons.
fn closes_cycle(edges: &HashMap<String, HashSet<String>>, from: &str, to: &str) -> bool {
    if from == to {
        return true;
    }
    let mut stack = vec![from];
    let mut seen: HashSet<&str> = HashSet::new();
    while let Some(node) = stack.pop() {
        if !seen.insert(node) {
            continue;
        }
        if let Some(inputs) = edges.get(node) {
            for input in inputs {
                if input == to {
                    return true;
                }
                stack.push(input);
            }
        }
    }
    false
}

/// SHA-256 of `kind ‖ 0x00 ‖ from ‖ 0x00 ‖ to`: one triple in 32 bytes.
fn edge_key(kind: &str, from: &str, to: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(kind.as_bytes());
    hasher.update([0u8]);
    hasher.update(from.as_bytes());
    hasher.update([0u8]);
    hasher.update(to.as_bytes());
    hasher.finalize().into()
}

impl Ledger {
    /// A ledger with no writer lock guard, for tests.
    #[cfg(test)]
    pub(crate) fn open(path: PathBuf) -> Self {
        Self::build(path, None, None)
    }

    /// A test ledger that signs its stored roots with the key at `key_path`.
    #[cfg(test)]
    pub(crate) fn open_signed(path: PathBuf, key_path: PathBuf) -> Self {
        Self::build(path, None, Some(key_path))
    }

    /// Cut a torn final line, then return an appender that has not opened the
    /// file and checks `guard` before every append. Called only by
    /// `WriterLock::acquire`.
    ///
    /// A missing file is left missing. Any other failure, such as
    /// `provenance/` being a regular file, is a `warn!`: the appender is still
    /// returned, and its first append reports the error.
    ///
    /// Stored roots are signed with the key at
    /// [`signing::default_key_path`], `~/.agent/provenance_key.json`.
    pub(crate) fn open_guarded(path: PathBuf, guard: StoreGuard) -> Self {
        Self::build(path, Some(guard), signing::default_key_path())
    }

    fn build(path: PathBuf, guard: Option<StoreGuard>, key_path: Option<PathBuf>) -> Self {
        for file in [
            path.clone(),
            path.with_file_name(ROOTS_FILE_NAME),
            path.with_file_name(REMOVALS_FILE_NAME),
            path.with_file_name(crate::labels::LABELS_FILE_NAME),
        ] {
            if let Err(e) = cut_torn_tail(&file) {
                tracing::warn!(
                    path = %file.display(),
                    error = %e,
                    "could not check a provenance file for a torn final line"
                );
            }
        }
        Self {
            inner: Arc::new(LedgerInner {
                path,
                open: Mutex::new(None),
                guard,
                key_path,
            }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// The writer lock's [`StoreGuard::check`] (DRM-51); `Ok` for a test
    /// ledger, which has no guard.
    pub fn check_store(&self) -> Result<(), StoreReplaced> {
        match &self.inner.guard {
            Some(guard) => guard.check(),
            None => Ok(()),
        }
    }

    /// Has the writer lock's guard tripped? `false` for a test ledger.
    pub fn store_replaced(&self) -> bool {
        self.inner
            .guard
            .as_ref()
            .is_some_and(StoreGuard::is_replaced)
    }

    /// Append `edges`, skipping any `(kind, from, to)` already in the file or
    /// earlier in `edges`. An empty slice writes nothing and creates nothing.
    ///
    /// The file's triples are read once, when the first non-empty append opens
    /// it, and kept: this appender is the only writer while its process holds
    /// the project writer lock (BZR-1243). An edge counts as held only after
    /// its line is written and synced, so a failed append leaves its edges for
    /// the caller's retry.
    ///
    /// Never truncates: complete lines are never rewritten or reordered.
    pub fn append(&self, edges: &[(Kind, String, String)]) -> Result<(), ProvenanceError> {
        if edges.is_empty() {
            return Ok(());
        }
        self.check_store()?;
        let mut slot = self.inner.open.lock().expect("ledger mutex poisoned");
        if slot.is_none() {
            *slot = Some(self.open_and_load()?);
        }
        let open = slot.as_mut().expect("opened above");

        let mut chosen: HashSet<[u8; 32]> = HashSet::new();
        let mut out = Vec::new();
        for (kind, from, to) in edges {
            let key = edge_key(kind.as_str(), from, to);
            if open.seen.contains(&key) || !chosen.insert(key) {
                continue;
            }
            serde_json::to_writer(
                &mut out,
                &EdgeLine {
                    schema_version: PROVENANCE_SCHEMA_VERSION,
                    kind: *kind,
                    from,
                    to,
                },
            )?;
            out.push(b'\n');
        }

        #[cfg(test)]
        if self
            .inner
            .path
            .with_file_name("failpoint-ledger-write")
            .exists()
        {
            return Err(io::Error::other("failpoint-ledger-write").into());
        }
        if !out.is_empty() {
            open.file.write_all(&out)?;
            open.file.sync_data()?;
        }
        open.seen.extend(chosen);
        Ok(())
    }

    /// Append the dream cycle's `lesson_input` edges (DMD-251), skipping any
    /// already in the file or earlier in `inputs`; same durability rules as
    /// [`Self::append`]. An edge from one lesson to another that would make
    /// a cycle among lesson inputs is refused: it is left out with a warning
    /// and the rest are written. Only the edge is refused, never an event.
    pub fn append_inputs(&self, inputs: &[LessonInput]) -> Result<(), ProvenanceError> {
        if inputs.is_empty() {
            return Ok(());
        }
        self.check_store()?;
        let mut slot = self.inner.open.lock().expect("ledger mutex poisoned");
        if slot.is_none() {
            *slot = Some(self.open_and_load()?);
        }
        let open = slot.as_mut().expect("opened above");

        let mut chosen: HashSet<[u8; 32]> = HashSet::new();
        let mut lesson_edges = open.lesson_inputs.clone();
        let mut out = Vec::new();
        for input in inputs {
            let key = input_key(&input.from, &input.to, &input.cycle_id);
            if open.seen.contains(&key) || chosen.contains(&key) {
                continue;
            }
            if input.from.starts_with("lsn_") {
                if closes_cycle(&lesson_edges, &input.from, &input.to) {
                    tracing::warn!(
                        from = %input.from,
                        to = %input.to,
                        cycle_id = %input.cycle_id,
                        "refused a lesson input edge that would make a cycle"
                    );
                    continue;
                }
                lesson_edges
                    .entry(input.to.clone())
                    .or_default()
                    .insert(input.from.clone());
            }
            chosen.insert(key);
            serde_json::to_writer(
                &mut out,
                &InputLine {
                    schema_version: PROVENANCE_SCHEMA_VERSION,
                    kind: LESSON_INPUT_KIND,
                    from: &input.from,
                    to: &input.to,
                    cycle_id: &input.cycle_id,
                },
            )?;
            out.push(b'\n');
        }
        if !out.is_empty() {
            open.file.write_all(&out)?;
            open.file.sync_data()?;
        }
        open.seen.extend(chosen);
        open.lesson_inputs = lesson_edges;
        Ok(())
    }

    /// The stored root history beside the ledger.
    pub fn roots_path(&self) -> PathBuf {
        self.inner.path.with_file_name(ROOTS_FILE_NAME)
    }

    /// The removal records beside the ledger (DMD-143).
    pub fn removals_path(&self) -> PathBuf {
        self.inner.path.with_file_name(REMOVALS_FILE_NAME)
    }

    /// Append one signed removal record (DMD-143): `event_id` was forgotten
    /// at `now_sec`, the ledger's root afterwards was `ledger_root`, and the
    /// forget receipt's bytes hash to `receipt_sha256`. Ids and hashes only,
    /// never content. Signed like a stored root; unsigned with a warning when
    /// the key cannot be loaded. Call [`Self::record_root`] after it, so a
    /// stored root covers the record. Never rewrites a line.
    ///
    /// `cap` is the forgotten event's trust label (DMD-251), kept in the
    /// signed record so a lesson that used the event reads at most that
    /// label until the next cycle, across restarts.
    pub fn record_removal(
        &self,
        now_sec: i64,
        event_id: &str,
        ledger_root: &str,
        receipt_sha256: &str,
        cap: crate::labels::Label,
    ) -> Result<(), ProvenanceError> {
        self.check_store()?;
        let _held = self.inner.open.lock().expect("ledger mutex poisoned");
        let mut line = RemovalLine {
            schema_version: REMOVAL_SCHEMA_VERSION.to_owned(),
            at: rfc3339(now_sec),
            event_id: event_id.to_owned(),
            ledger_root: ledger_root.to_owned(),
            receipt_sha256: receipt_sha256.to_owned(),
            label: Some(cap.as_str().to_owned()),
            rank: Some(cap.rank()),
            signature: None,
        };
        line.signature = self.signature_over(&line.signed_bytes(), "removal record");
        let mut out = serde_json::to_vec(&line)?;
        out.push(b'\n');
        let path = self.removals_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new().append(true).create(true).open(&path)?;
        file.write_all(&out)?;
        file.sync_data()?;
        Ok(())
    }

    /// The trust label evidence beside the ledger (DMD-250).
    pub fn labels_path(&self) -> PathBuf {
        self.inner
            .path
            .with_file_name(crate::labels::LABELS_FILE_NAME)
    }

    /// The review decisions beside the ledger (DMD-129).
    pub fn review_path(&self) -> PathBuf {
        self.inner
            .path
            .with_file_name(crate::review::REVIEW_FILE_NAME)
    }

    /// Store the ledger's current root (DMD-125): append one line to
    /// `roots.jsonl` with the ledger's byte length, line count, SHA-256 of
    /// those bytes and the Merkle root over them. `now_sec` stamps `at`.
    ///
    /// Holds the append mutex while it reads, so no edge of this process
    /// lands mid-read; the writer lock keeps other processes out. Only
    /// complete lines are covered. Writes nothing when the ledger is missing
    /// or empty, or when the last stored line already covers the same bytes,
    /// so a retried roll-forward stores one line. Never rewrites a stored
    /// line.
    ///
    /// The line is signed with the provenance key (DMD-38), which is created
    /// on first use. If the key cannot be read or created, the line is stored
    /// without a signature and a warning is logged: a cycle or forget never
    /// fails over the key.
    pub fn record_root(&self, now_sec: i64) -> Result<(), ProvenanceError> {
        self.check_store()?;
        let _held = self.inner.open.lock().expect("ledger mutex poisoned");
        let bytes = match fs::read(&self.inner.path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let covered = &bytes[..bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1)];
        if covered.is_empty() {
            return Ok(());
        }
        let removals = match fs::read(self.removals_path()) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let removals = &removals[..removals
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1)];
        // DMD-250: the label lines, complete lines only, as for removals.
        let labels = read_or_empty(&self.labels_path())?;
        let labels = &labels[..labels
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1)];
        // DMD-129: the review decisions, the same way.
        let review = read_or_empty(&self.review_path())?;
        let review = &review[..review
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1)];
        let line = StoredRootLine {
            schema_version: ROOT_SCHEMA_VERSION.to_owned(),
            at: rfc3339(now_sec),
            ledger_lines: covered.iter().filter(|b| **b == b'\n').count() as u64,
            ledger_bytes: covered.len() as u64,
            ledger_sha256: to_hex(&Sha256::digest(covered)),
            root: root_of(covered),
            removals_lines: Some(removals.iter().filter(|b| **b == b'\n').count() as u64),
            removals_bytes: Some(removals.len() as u64),
            removals_sha256: Some(to_hex(&Sha256::digest(removals))),
            labels_lines: Some(labels.iter().filter(|b| **b == b'\n').count() as u64),
            labels_bytes: Some(labels.len() as u64),
            labels_sha256: Some(to_hex(&Sha256::digest(labels))),
            review_lines: Some(review.iter().filter(|b| **b == b'\n').count() as u64),
            review_bytes: Some(review.len() as u64),
            review_sha256: Some(to_hex(&Sha256::digest(review))),
            signature: None,
        };

        let roots = self.roots_path();
        let history = match fs::read(&roots) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let last = history
            .split(|b| *b == b'\n')
            .rev()
            .find(|l| !l.is_empty())
            .and_then(|l| serde_json::from_slice::<StoredRootLine>(l).ok());
        if last.is_some_and(|l| {
            l.ledger_bytes == line.ledger_bytes
                && l.ledger_sha256 == line.ledger_sha256
                && (l.removals_sha256 == line.removals_sha256
                    || (l.removals_sha256.is_none() && removals.is_empty()))
                && (l.labels_sha256 == line.labels_sha256
                    || (l.labels_sha256.is_none() && labels.is_empty()))
                && (l.review_sha256 == line.review_sha256
                    || (l.review_sha256.is_none() && review.is_empty()))
        }) {
            return Ok(());
        }

        let line = self.sign_root(line);
        let mut out = serde_json::to_vec(&line)?;
        out.push(b'\n');
        let mut file = OpenOptions::new().append(true).create(true).open(&roots)?;
        file.write_all(&out)?;
        file.sync_data()?;
        Ok(())
    }

    /// `line` with its signature, or as it is when there is no key path or
    /// the key cannot be read or created.
    fn sign_root(&self, mut line: StoredRootLine) -> StoredRootLine {
        line.signature = self.signature_over(&line.signed_bytes(), "stored root");
        line
    }

    /// The provenance key's signature over `bytes`, or `None` (with a
    /// warning naming `what`) when there is no key path or the key cannot be
    /// read or created.
    fn signature_over(&self, bytes: &[u8], what: &str) -> Option<Signature> {
        let path = self.inner.key_path.as_ref()?;
        match ProvenanceKey::load_or_create(path) {
            Ok(key) => Some(key.sign(bytes)),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "could not load the provenance key; the {what} is not signed"
                );
                None
            }
        }
    }

    /// Open the file for append and read every triple it holds, through the
    /// same fd. `O_APPEND` still sends every write to the end.
    fn open_and_load(&self) -> Result<Open, ProvenanceError> {
        if let Some(parent) = self.inner.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&self.inner.path)?;
        file.seek(SeekFrom::Start(0))?;
        let mut existing = Vec::new();
        file.read_to_end(&mut existing)?;
        let mut seen = HashSet::new();
        let mut lesson_inputs: HashMap<String, HashSet<String>> = HashMap::new();
        for line in existing
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .filter_map(|line| serde_json::from_slice::<ExistingLine>(line).ok())
        {
            seen.insert(line.key());
            if line.kind == LESSON_INPUT_KIND && line.from.starts_with("lsn_") {
                lesson_inputs.entry(line.to).or_default().insert(line.from);
            }
        }
        Ok(Open {
            file,
            seen,
            lesson_inputs,
        })
    }
}

/// Truncate `path` to just after its last `\n` when it does not end in one.
pub(crate) fn cut_torn_tail(path: &Path) -> io::Result<()> {
    let mut file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if bytes.last().is_none_or(|b| *b == b'\n') {
        return Ok(());
    }
    let keep = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    file.set_len(keep as u64)?;
    file.sync_data()?;
    tracing::warn!(
        path = %path.display(),
        bytes = bytes.len() - keep,
        "cut a torn final line from the provenance ledger"
    );
    Ok(())
}

/// The `lesson_citation` and `recurrence` edges of `file`: one citation edge
/// per `citations` id, in order, to `lsn_<first lesson id>`, then one
/// `recurrence` edge, exemplar → `cluster_key`, when `cluster_listed` (the
/// recurrence sidecar lists `cluster_key`). A file with no lesson has no edges.
///
/// The one edge rule: a cycle's or a forget's plan lists these edges for the
/// commit to append, and [`verify`] expects them of the live files.
#[must_use]
pub fn lesson_edges(file: &LessonsFile, cluster_listed: bool) -> Vec<(Kind, String, String)> {
    let Some(exemplar) = file.lessons.first().map(|l| l.id.clone()) else {
        return Vec::new();
    };
    let lesson_doc = format!("lsn_{exemplar}");
    let mut edges: Vec<(Kind, String, String)> = file
        .citations
        .iter()
        .map(|id| (Kind::LessonCitation, id.clone(), lesson_doc.clone()))
        .collect();
    if cluster_listed {
        edges.push((Kind::Recurrence, exemplar, file.cluster_key.clone()));
    }
    edges
}

/// The lesson edges the trust label join reads (DMD-251), from complete,
/// well-formed ledger lines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LessonSources {
    /// Lesson `lsn_` id → the inputs of the latest cycle that wrote it, in
    /// ledger order. Only the last `cycle_id` seen for a lesson counts.
    pub latest_inputs: HashMap<String, Vec<String>>,
    /// Lesson `lsn_` id → every event a `lesson_citation` edge names for it,
    /// in ledger order.
    pub citations: HashMap<String, Vec<String>>,
}

/// [`LessonSources`] of ledger `bytes`. Corrupt lines, unknown kinds and a
/// torn final line are skipped.
#[must_use]
pub fn lesson_sources(bytes: &[u8]) -> LessonSources {
    let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let mut out = LessonSources::default();
    let mut latest_cycle: HashMap<String, String> = HashMap::new();
    for raw in bytes[..end].split(|b| *b == b'\n') {
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(line) = serde_json::from_slice::<VerifyLine>(raw) else {
            continue;
        };
        match classify(&line) {
            LineClass::LessonInput => {
                let cycle = line.cycle_id.unwrap_or_default();
                let inputs = out.latest_inputs.entry(line.to.clone()).or_default();
                if latest_cycle.get(&line.to) != Some(&cycle) {
                    inputs.clear();
                    latest_cycle.insert(line.to, cycle);
                }
                inputs.push(line.from);
            }
            LineClass::Good if line.kind == Kind::LessonCitation.as_str() => {
                out.citations.entry(line.to).or_default().push(line.from);
            }
            _ => {}
        }
    }
    out
}

/// Result of [`verify`]. `root` is the Merkle root recomputed from the good
/// lines. [`verify_roots`] compares the ledger with the stored roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenanceReport {
    pub root: String,
    pub orphans: Vec<EdgeFault>,
    pub missing: Vec<EdgeFault>,
    pub corrupt_lines: Vec<u64>,
    pub skipped_unknown_kind: u64,
}

/// One edge [`verify`] flagged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeFault {
    /// 1-based ledger line; 0 when the edge was expected and is absent.
    pub line: u64,
    pub kind: String,
    pub from: String,
    pub to: String,
}

/// Full wire shape for the checker: all four fields must be strings.
#[derive(Deserialize)]
struct VerifyLine {
    schema_version: String,
    kind: String,
    from: String,
    to: String,
    /// Only on a `lesson_input` line (DMD-251).
    #[serde(default)]
    cycle_id: Option<String>,
}

enum LineClass {
    Good,
    /// A well-formed `lesson_input` line (DMD-251). Covered by the stored
    /// root's bytes, but not a Merkle leaf and not an orphan or missing edge.
    LessonInput,
    Corrupt,
    UnknownKind,
}

fn is_lesson_doc(s: &str) -> bool {
    s.strip_prefix("lsn_").is_some_and(is_event_id)
}

fn is_event_id(s: &str) -> bool {
    EventId::parse(s).is_ok()
}

fn classify(line: &VerifyLine) -> LineClass {
    if line.schema_version != PROVENANCE_SCHEMA_VERSION {
        return LineClass::Corrupt;
    }
    let ok = match line.kind.as_str() {
        "lesson_citation" => {
            is_event_id(&line.from) && line.to.strip_prefix("lsn_").is_some_and(is_event_id)
        }
        "index_doc" => is_event_id(&line.from) && line.to == line.from,
        "recurrence" => {
            is_event_id(&line.from)
                && !line.to.is_empty()
                && !line.to.chars().any(char::is_whitespace)
        }
        LESSON_INPUT_KIND => {
            let ok = (is_event_id(&line.from) || is_lesson_doc(&line.from))
                && is_lesson_doc(&line.to)
                && line
                    .cycle_id
                    .as_deref()
                    .is_some_and(|c| !c.is_empty() && !c.chars().any(char::is_whitespace));
            return if ok {
                LineClass::LessonInput
            } else {
                LineClass::Corrupt
            };
        }
        // Reserved: the format forbids writing it, so its presence is corruption.
        "embedding" => false,
        _ => return LineClass::UnknownKind,
    };
    if ok {
        LineClass::Good
    } else {
        LineClass::Corrupt
    }
}

/// Merkle root over the given leaves (already unique and byte-sorted), per
/// `docs/provenance.md`: leaf = SHA-256(id), parent = SHA-256(left || right)
/// over raw bytes, odd node promoted unchanged, empty = SHA-256("").
fn merkle_root<'a>(leaves: impl Iterator<Item = &'a str>) -> [u8; 32] {
    let mut level: Vec<[u8; 32]> = leaves
        .map(|id| Sha256::digest(id.as_bytes()).into())
        .collect();
    if level.is_empty() {
        return Sha256::digest([]).into();
    }
    while level.len() > 1 {
        level = level
            .chunks(2)
            .map(|pair| match pair {
                [l, r] => {
                    let mut h = Sha256::new();
                    h.update(l);
                    h.update(r);
                    h.finalize().into()
                }
                [odd] => *odd,
                _ => unreachable!("chunks(2) yields one or two nodes"),
            })
            .collect();
    }
    level[0]
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// The ledger's lines, sorted by [`classify`].
struct Parsed {
    good: Vec<(u64, VerifyLine)>,
    corrupt_lines: Vec<u64>,
    skipped_unknown_kind: u64,
}

fn parse(bytes: &[u8]) -> Parsed {
    let mut parsed = Parsed {
        good: Vec::new(),
        corrupt_lines: Vec::new(),
        skipped_unknown_kind: 0,
    };
    for (idx, raw) in bytes.split(|b| *b == b'\n').enumerate() {
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let line_no = idx as u64 + 1;
        let Ok(line) = serde_json::from_slice::<VerifyLine>(raw) else {
            parsed.corrupt_lines.push(line_no);
            continue;
        };
        match classify(&line) {
            LineClass::Good => parsed.good.push((line_no, line)),
            LineClass::LessonInput => {}
            LineClass::Corrupt => parsed.corrupt_lines.push(line_no),
            LineClass::UnknownKind => parsed.skipped_unknown_kind += 1,
        }
    }
    parsed
}

/// The hex Merkle root over the `from` of every good line.
fn root_over(good: &[(u64, VerifyLine)]) -> String {
    let leaves: BTreeSet<&str> = good.iter().map(|(_, l)| l.from.as_str()).collect();
    to_hex(&merkle_root(leaves.into_iter()))
}

/// The hex Merkle root of ledger bytes, as [`verify`] computes it.
pub(crate) fn root_of(bytes: &[u8]) -> String {
    root_over(&parse(bytes).good)
}

/// Check the ledger against the live memory files. Read-only: it never
/// writes the ledger or `LESSONS.md` and never repairs a line.
///
/// A missing ledger is `Ok` with the empty-ledger root. Corrupt lines
/// (unparseable, wrong `schema_version`, `embedding`, or a known kind with a
/// bad shape) and unknown kinds are left out of the root. An orphan is a good
/// edge whose `from` is absent from the live JSONL; orphans stay in the root.
/// An event with no `index_doc` edge is not reported: edges land after the
/// index commit, and the next coverage pass backfills any a crash skipped.
pub fn verify(agent_root: &AgentRoot) -> Result<ProvenanceReport, ProvenanceError> {
    let bytes = match fs::read(agent_root.provenance_ledger()) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };

    let Parsed {
        good,
        corrupt_lines,
        skipped_unknown_kind,
    } = parse(&bytes);
    let root = root_over(&good);

    let live: HashSet<String> = episodic::read_all(&agent_root.episodic_jsonl())?
        .into_iter()
        .map(|ev| ev.id.as_str().to_owned())
        .collect();
    let orphans = good
        .iter()
        .filter(|(_, l)| !live.contains(&l.from))
        .map(|(n, l)| EdgeFault {
            line: *n,
            kind: l.kind.clone(),
            from: l.from.clone(),
            to: l.to.clone(),
        })
        .collect();

    let present: HashSet<(&str, &str, &str)> = good
        .iter()
        .map(|(_, l)| (l.kind.as_str(), l.from.as_str(), l.to.as_str()))
        .collect();
    let mut expected: Vec<(Kind, String, String)> = Vec::new();
    if let Ok(doc) = lessons::read_lessons_doc(&agent_root.lessons_md()) {
        let sidecar_path = agent_root.semantic_dir().join("recurrence_counts.json");
        let sidecar = fs::read_to_string(&sidecar_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<RecurrenceSidecar>(&raw).ok());
        // One section per lesson cluster (DMD-145), each with its own edges.
        for file in &doc.sections {
            let listed = sidecar.as_ref().is_some_and(|s| {
                s.clusters
                    .iter()
                    .any(|c| c.skill_action == file.cluster_key)
            });
            expected.extend(lesson_edges(file, listed));
        }
    }
    let missing = expected
        .into_iter()
        .filter(|(k, f, t)| !present.contains(&(k.as_str(), f.as_str(), t.as_str())))
        .map(|(k, from, to)| EdgeFault {
            line: 0,
            kind: k.as_str().to_owned(),
            from,
            to,
        })
        .collect();

    Ok(ProvenanceReport {
        root,
        orphans,
        missing,
        corrupt_lines,
        skipped_unknown_kind,
    })
}

/// One line of `roots.jsonl`. Field order is the key order on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredRootLine {
    /// [`ROOT_SCHEMA_VERSION`], or [`ROOT_SCHEMA_VERSION_1_0`] on a line an
    /// older dreamd stored.
    pub schema_version: String,
    /// When the root was stored, RFC 3339 UTC.
    pub at: String,
    /// Complete ledger lines covered: the count of `\n` in the covered bytes.
    pub ledger_lines: u64,
    /// Ledger bytes covered, from the start of the file.
    pub ledger_bytes: u64,
    /// SHA-256 of those bytes, 64 lowercase hex.
    pub ledger_sha256: String,
    /// Merkle root of those bytes, 64 lowercase hex.
    pub root: String,
    /// Complete lines of `removals.jsonl` covered (DMD-143). Absent on a 1.0
    /// line and on a 1.1 line stored before removal records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removals_lines: Option<u64>,
    /// Bytes of `removals.jsonl` covered, from the start of the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removals_bytes: Option<u64>,
    /// SHA-256 of those bytes, 64 lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removals_sha256: Option<String>,
    /// Complete lines of `labels.jsonl` covered (DMD-250). Present on a 1.2
    /// line only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels_lines: Option<u64>,
    /// Bytes of `labels.jsonl` covered, from the start of the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels_bytes: Option<u64>,
    /// SHA-256 of those bytes, 64 lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels_sha256: Option<String>,
    /// Complete lines of `review.jsonl` covered (DMD-129). Present on a 1.3
    /// line only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_lines: Option<u64>,
    /// Bytes of `review.jsonl` covered, from the start of the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_bytes: Option<u64>,
    /// SHA-256 of those bytes, 64 lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_sha256: Option<String>,
    /// The provenance key's signature over [`Self::signed_bytes`] (DMD-38).
    /// Absent on a 1.0 line, and on a 1.1 or 1.2 line stored without the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<Signature>,
}

impl StoredRootLine {
    /// The bytes the signature covers: the line's compact JSON without the
    /// `signature` key and without the trailing newline.
    #[must_use]
    pub fn signed_bytes(&self) -> Vec<u8> {
        let unsigned = Self {
            signature: None,
            ..self.clone()
        };
        // Strings and integers only: serialization cannot fail.
        serde_json::to_vec(&unsigned).expect("stored root serializes")
    }
}

/// One line of `removals.jsonl` (DMD-143). Field order is the key order on
/// the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemovalLine {
    /// [`REMOVAL_SCHEMA_VERSION`].
    pub schema_version: String,
    /// When the forget ran, RFC 3339 UTC to the second.
    pub at: String,
    /// The forgotten event's id. Kept on purpose: the record says what was
    /// removed. Never the event's content.
    pub event_id: String,
    /// The ledger's Merkle root after the forget, 64 lowercase hex. The same
    /// as the receipt's `root`.
    pub ledger_root: String,
    /// SHA-256 of the forget receipt's bytes, trailing newline included, 64
    /// lowercase hex. The receipt is rendered whether or not `--proof`
    /// wrote it to a file.
    pub receipt_sha256: String,
    /// The forgotten event's trust label at the forget (DMD-251): the cap a
    /// lesson that used the event reads, marked stale, until the next cycle.
    /// Absent on a `removal/1.0` record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The rank of `label`. Absent on a `removal/1.0` record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<u32>,
    /// The provenance key's signature over [`Self::signed_bytes`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<Signature>,
}

impl RemovalLine {
    /// The cap this record keeps (DMD-251): its `label`, or, for a name this
    /// version does not know, its `rank` read down to a known label. `None`
    /// on a `removal/1.0` record.
    #[must_use]
    pub fn cap(&self) -> Option<crate::labels::Label> {
        if self.label.is_none() && self.rank.is_none() {
            return None;
        }
        Some(crate::labels::Label::from_stored(
            self.label.as_deref(),
            self.rank,
        ))
    }

    /// The bytes the signature covers: the line's compact JSON without
    /// `signature` and without the trailing newline.
    #[must_use]
    pub fn signed_bytes(&self) -> Vec<u8> {
        let unsigned = Self {
            signature: None,
            ..self.clone()
        };
        serde_json::to_vec(&unsigned).expect("removal record serializes")
    }
}

/// Why a stored root no longer matches the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootMismatch {
    /// The ledger is shorter than the bytes the stored root covers: lines
    /// were removed or the file was truncated or deleted.
    LedgerShorter,
    /// The covered bytes have a different SHA-256: a covered line was edited,
    /// removed, reordered or inserted.
    BytesChanged,
    /// The covered bytes match, but their Merkle root is not the stored one:
    /// the stored line itself was edited.
    RootChanged,
    /// The line's signature does not verify over the line (DMD-38): the
    /// line was edited after it was signed, or the signature is not valid.
    BadSignature,
    /// An unsigned line after a signed one (DMD-38): a root was stored
    /// without the key, or a line was added by hand.
    UnsignedAfterSigned,
    /// `removals.jsonl` is shorter than the bytes the stored root covers: a
    /// removal record was deleted, or the file was cut or removed (DMD-143).
    RemovalsShorter,
    /// The covered bytes of `removals.jsonl` no longer hash to
    /// `removals_sha256`: a removal record was edited, removed or inserted.
    RemovalsChanged,
    /// `labels.jsonl` is shorter than the bytes the stored root covers: a
    /// label line was deleted, or the file was cut or removed (DMD-252).
    LabelsShorter,
    /// The covered bytes of `labels.jsonl` no longer hash to
    /// `labels_sha256`: a label line was edited, removed or inserted.
    LabelsChanged,
    /// `review.jsonl` is shorter than the bytes the stored root covers: a
    /// review decision was deleted, or the file was cut or removed (DMD-129).
    ReviewShorter,
    /// The covered bytes of `review.jsonl` no longer hash to
    /// `review_sha256`: a review decision was edited, removed or inserted.
    ReviewChanged,
}

impl RootMismatch {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LedgerShorter => "ledger_shorter",
            Self::BytesChanged => "bytes_changed",
            Self::RootChanged => "root_changed",
            Self::BadSignature => "bad_signature",
            Self::UnsignedAfterSigned => "unsigned_after_signed",
            Self::RemovalsShorter => "removals_shorter",
            Self::RemovalsChanged => "removals_changed",
            Self::LabelsShorter => "labels_shorter",
            Self::LabelsChanged => "labels_changed",
            Self::ReviewShorter => "review_shorter",
            Self::ReviewChanged => "review_changed",
        }
    }
}

/// One stored root [`verify_roots`] flagged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootFault {
    /// 1-based line in `roots.jsonl`.
    pub line: u64,
    pub reason: RootMismatch,
    pub stored: StoredRootLine,
}

/// Result of [`verify_roots`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootsReport {
    /// Well-formed stored root lines.
    pub stored: u64,
    /// Of those, the lines that carry a signature, valid or not.
    pub signed: u64,
    /// [`signing::key_id`] of each public key that signed a line, in the
    /// order first seen.
    pub key_ids: Vec<String>,
    /// The last well-formed stored line, if any.
    pub last: Option<StoredRootLine>,
    pub faults: Vec<RootFault>,
    /// `roots.jsonl` lines that are not a stored root. An unterminated final
    /// fragment (a torn write the next writer cuts) is not counted.
    pub corrupt_lines: Vec<u64>,
}

impl RootsReport {
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.faults.is_empty() && self.corrupt_lines.is_empty()
    }
}

/// The provenance files, wherever they are. [`ProvenanceFiles::of`] is a
/// project's own; [`ProvenanceFiles::in_dir`] is a folder holding copies, as
/// an auditor gets them (DMD-128).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenanceFiles {
    pub ledger: PathBuf,
    pub roots: PathBuf,
    pub removals: PathBuf,
    /// `labels.jsonl` (DMD-250). A copy without it (an audit bundle from
    /// before DMD-252) reads as an empty file.
    pub labels: PathBuf,
    /// `review.jsonl` (DMD-129). A copy without it reads as an empty file.
    pub review: PathBuf,
}

impl ProvenanceFiles {
    /// The files under `<project>/.agent/.dreamd/provenance/`.
    #[must_use]
    pub fn of(agent_root: &AgentRoot) -> Self {
        Self {
            ledger: agent_root.provenance_ledger(),
            roots: agent_root.provenance_roots(),
            removals: agent_root.provenance_removals(),
            labels: agent_root.provenance_labels(),
            review: agent_root.provenance_review(),
        }
    }

    /// `ledger.jsonl`, `roots.jsonl`, `removals.jsonl`, `labels.jsonl` and
    /// `review.jsonl` in `dir`.
    #[must_use]
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            ledger: dir.join(LEDGER_FILE_NAME),
            roots: dir.join(ROOTS_FILE_NAME),
            removals: dir.join(REMOVALS_FILE_NAME),
            labels: dir.join(crate::labels::LABELS_FILE_NAME),
            review: dir.join(crate::review::REVIEW_FILE_NAME),
        }
    }
}

/// The file's bytes, or none when it does not exist.
pub(crate) fn read_or_empty(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Ok(b) => Ok(b),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Is `line` a stored root this version reads: a 1.3 line, a 1.2 line with
/// no review keys, a 1.1 line with no label or review keys, or a 1.0 line
/// with neither a signature nor removal, label or review keys?
pub(crate) fn is_readable_root(line: &StoredRootLine) -> bool {
    let no_review =
        line.review_lines.is_none() && line.review_bytes.is_none() && line.review_sha256.is_none();
    let no_labels = no_review
        && line.labels_lines.is_none()
        && line.labels_bytes.is_none()
        && line.labels_sha256.is_none();
    line.schema_version == ROOT_SCHEMA_VERSION
        || (line.schema_version == ROOT_SCHEMA_VERSION_1_2 && no_review)
        || (line.schema_version == ROOT_SCHEMA_VERSION_1_1 && no_labels)
        || (line.schema_version == ROOT_SCHEMA_VERSION_1_0
            && no_labels
            && line.signature.is_none()
            && line.removals_sha256.is_none())
}

/// The well-formed lines of `roots.jsonl` with their 1-based line numbers,
/// and the numbers of the lines that are not stored roots. An unterminated
/// final fragment is a torn write and is neither.
pub fn parse_stored_roots(history: &[u8]) -> (Vec<(u64, StoredRootLine)>, Vec<u64>) {
    let mut stored = Vec::new();
    let mut corrupt_lines = Vec::new();
    let terminated = history
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |i| i + 1);
    for (idx, raw) in history[..terminated].split(|b| *b == b'\n').enumerate() {
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let line_no = idx as u64 + 1;
        match serde_json::from_slice::<StoredRootLine>(raw) {
            Ok(l) if is_readable_root(&l) => stored.push((line_no, l)),
            _ => corrupt_lines.push(line_no),
        }
    }
    (stored, corrupt_lines)
}

/// The Merkle leaves of ledger bytes: the unique `from` of every good line,
/// byte-sorted, as the root is computed over them.
pub(crate) fn leaves_of(bytes: &[u8]) -> Vec<String> {
    let leaves: BTreeSet<String> = parse(bytes).good.into_iter().map(|(_, l)| l.from).collect();
    leaves.into_iter().collect()
}

/// Compare every stored root with the ledger as it is now (DMD-125).
/// Read-only. A missing `roots.jsonl` is an empty, clean report.
///
/// Each stored line must still describe a prefix of the ledger: the ledger
/// must be at least `ledger_bytes` long, and those bytes must hash to
/// `ledger_sha256`. Edges appended after a stored root are not faults. The
/// Merkle root is recomputed for the longest stored prefix that matches, and
/// for any stored line covering those same bytes. One pass over the ledger.
pub fn verify_roots(agent_root: &AgentRoot) -> Result<RootsReport, ProvenanceError> {
    verify_roots_in(&ProvenanceFiles::of(agent_root))
}

/// [`verify_roots`] over the files at `files`, which need not be inside a
/// project: `dreamd verify --store` reads a copied provenance folder.
pub fn verify_roots_in(files: &ProvenanceFiles) -> Result<RootsReport, ProvenanceError> {
    let history = read_or_empty(&files.roots)?;
    let ledger = read_or_empty(&files.ledger)?;
    let (stored, corrupt_lines) = parse_stored_roots(&history);

    // Signatures (DMD-38), in file order.
    let mut faults: Vec<RootFault> = Vec::new();
    let mut signed = 0u64;
    let mut key_ids: Vec<String> = Vec::new();
    let mut seen_signed = false;
    for (line, entry) in &stored {
        let fault = |reason| RootFault {
            line: *line,
            reason,
            stored: entry.clone(),
        };
        match &entry.signature {
            Some(sig) => {
                signed += 1;
                seen_signed = true;
                let id = sig.key_id();
                if !key_ids.contains(&id) {
                    key_ids.push(id);
                }
                if !sig.verifies(&entry.signed_bytes()) {
                    faults.push(fault(RootMismatch::BadSignature));
                }
            }
            None if seen_signed => faults.push(fault(RootMismatch::UnsignedAfterSigned)),
            None => {}
        }
    }

    // The removal records (DMD-143) and the label lines (DMD-252) each line
    // covers: a prefix of each file, by length and SHA-256.
    let removals = read_or_empty(&files.removals)?;
    let labels = read_or_empty(&files.labels)?;
    let review = read_or_empty(&files.review)?;
    for (line, entry) in &stored {
        let covered = [
            (
                entry.removals_bytes,
                &entry.removals_sha256,
                &removals,
                RootMismatch::RemovalsShorter,
                RootMismatch::RemovalsChanged,
            ),
            (
                entry.labels_bytes,
                &entry.labels_sha256,
                &labels,
                RootMismatch::LabelsShorter,
                RootMismatch::LabelsChanged,
            ),
            (
                entry.review_bytes,
                &entry.review_sha256,
                &review,
                RootMismatch::ReviewShorter,
                RootMismatch::ReviewChanged,
            ),
        ];
        for (bytes, sha, file, shorter, changed) in covered {
            let reason = match (bytes, sha) {
                (None, None) => None,
                (Some(bytes), Some(sha)) => match usize::try_from(bytes) {
                    Ok(end) if end <= file.len() => {
                        (to_hex(&Sha256::digest(&file[..end])) != *sha).then_some(changed)
                    }
                    _ => Some(shorter),
                },
                _ => Some(changed),
            };
            if let Some(reason) = reason {
                faults.push(RootFault {
                    line: *line,
                    reason,
                    stored: entry.clone(),
                });
            }
        }
    }

    // Hash the ledger once, in order of covered length.
    let mut order: Vec<usize> = (0..stored.len()).collect();
    order.sort_by_key(|&i| (stored[i].1.ledger_bytes, i));
    let mut hasher = Sha256::new();
    let mut hashed = 0usize;
    let mut matched: Vec<usize> = Vec::new();
    for i in order {
        let (line, entry) = &stored[i];
        let fault = |reason| RootFault {
            line: *line,
            reason,
            stored: entry.clone(),
        };
        let Ok(end) = usize::try_from(entry.ledger_bytes) else {
            faults.push(fault(RootMismatch::LedgerShorter));
            continue;
        };
        if end > ledger.len() {
            faults.push(fault(RootMismatch::LedgerShorter));
            continue;
        }
        hasher.update(&ledger[hashed..end]);
        hashed = end;
        if to_hex(&hasher.clone().finalize()) == entry.ledger_sha256 {
            matched.push(i);
        } else {
            faults.push(fault(RootMismatch::BytesChanged));
        }
    }
    if let Some(longest) = matched.last().map(|&i| stored[i].1.ledger_bytes) {
        let end = usize::try_from(longest).expect("checked above");
        let root = root_of(&ledger[..end]);
        for &i in matched
            .iter()
            .filter(|&&i| stored[i].1.ledger_bytes == longest)
        {
            let (line, entry) = &stored[i];
            if entry.root != root {
                faults.push(RootFault {
                    line: *line,
                    reason: RootMismatch::RootChanged,
                    stored: entry.clone(),
                });
            }
        }
    }
    faults.sort_by_key(|f| f.line);

    Ok(RootsReport {
        stored: stored.len() as u64,
        signed,
        key_ids,
        last: stored.last().map(|(_, l)| l.clone()),
        faults,
        corrupt_lines,
    })
}

/// SHA-256 of `bytes`, 64 lowercase hex: the hash a removal record keeps of
/// its forget receipt (DMD-143).
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    to_hex(&Sha256::digest(bytes))
}

fn rfc3339(now_sec: i64) -> String {
    chrono::DateTime::from_timestamp(now_sec, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// One removal record, as [`verify_removals`] read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovalEntry {
    /// 1-based line in `removals.jsonl`.
    pub line: u64,
    pub record: RemovalLine,
}

/// Why [`verify_removals`] flagged a removal record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemovalFault {
    /// The record's signature does not verify over it.
    BadSignature,
    /// The record has no signature and comes after a signed one.
    UnsignedAfterSigned,
    /// No well-formed stored root has the record's `ledger_root`: the
    /// record does not match the root history.
    RootMismatch,
}

impl RemovalFault {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadSignature => "bad_signature",
            Self::UnsignedAfterSigned => "unsigned_after_signed",
            Self::RootMismatch => "removal_root_mismatch",
        }
    }
}

/// Result of [`verify_removals`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemovalsReport {
    /// Every well-formed record, in file order.
    pub records: Vec<RemovalEntry>,
    /// `(line, fault)` for each record flagged, in line order.
    pub faults: Vec<(u64, RemovalFault)>,
    /// Lines that are not a removal record. An unterminated final fragment
    /// (a torn write) is not counted.
    pub corrupt_lines: Vec<u64>,
}

impl RemovalsReport {
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.faults.is_empty() && self.corrupt_lines.is_empty()
    }
}

/// List the removal records (DMD-143) and check each one: its signature, an
/// unsigned record after a signed one, and that its `ledger_root` is the
/// root of some stored line in `roots.jsonl`. Read-only. A missing file is
/// an empty, clean report. Whether a record was deleted is [`verify_roots`]'
/// check, since every stored root covers the file.
pub fn verify_removals(agent_root: &AgentRoot) -> Result<RemovalsReport, ProvenanceError> {
    verify_removals_in(&ProvenanceFiles::of(agent_root))
}

/// [`verify_removals`] over the files at `files`.
pub fn verify_removals_in(files: &ProvenanceFiles) -> Result<RemovalsReport, ProvenanceError> {
    let bytes = match fs::read(&files.removals) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(RemovalsReport::default()),
        Err(e) => return Err(e.into()),
    };
    let stored_roots: HashSet<String> = match fs::read(&files.roots) {
        Ok(b) => b
            .split(|c| *c == b'\n')
            .filter_map(|l| serde_json::from_slice::<StoredRootLine>(l).ok())
            .map(|l| l.root)
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => HashSet::new(),
        Err(e) => return Err(e.into()),
    };
    let terminated = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let mut report = RemovalsReport::default();
    let mut seen_signed = false;
    for (idx, raw) in bytes[..terminated].split(|b| *b == b'\n').enumerate() {
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let line = idx as u64 + 1;
        let record = match serde_json::from_slice::<RemovalLine>(raw) {
            // A 1.0 record has no label keys; a 1.1 record has both.
            Ok(r)
                if (r.schema_version == REMOVAL_SCHEMA_VERSION
                    && r.label.is_some()
                    && r.rank.is_some())
                    || (r.schema_version == REMOVAL_SCHEMA_VERSION_1_0
                        && r.label.is_none()
                        && r.rank.is_none()) =>
            {
                r
            }
            _ => {
                report.corrupt_lines.push(line);
                continue;
            }
        };
        match &record.signature {
            Some(sig) => {
                seen_signed = true;
                if !sig.verifies(&record.signed_bytes()) {
                    report.faults.push((line, RemovalFault::BadSignature));
                }
            }
            None if seen_signed => report
                .faults
                .push((line, RemovalFault::UnsignedAfterSigned)),
            None => {}
        }
        if !stored_roots.contains(&record.ledger_root) {
            report.faults.push((line, RemovalFault::RootMismatch));
        }
        report.records.push(RemovalEntry { line, record });
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::ClusterCount;
    use crate::lessons::{Lesson, LessonsFile};

    const EVT_A: &str = "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    const EVT_B: &str = "evt_01ARZ3NDEKTSV4RRFFQ69G5FAW";

    fn ledger_lines(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn line_bytes_are_exact() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path().join("provenance/ledger.jsonl"));
        ledger
            .append(&[(Kind::LessonCitation, EVT_A.into(), format!("lsn_{EVT_A}"))])
            .unwrap();
        assert_eq!(
            fs::read(ledger.path()).unwrap(),
            b"{\"schema_version\":\"provenance/1.0\",\"kind\":\"lesson_citation\",\"from\":\"evt_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"to\":\"lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FAV\"}\n"
        );
    }

    #[test]
    fn duplicate_triple_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path().join("ledger.jsonl"));
        let edge = (Kind::IndexDoc, EVT_A.to_owned(), EVT_A.to_owned());
        ledger.append(std::slice::from_ref(&edge)).unwrap();
        ledger.append(&[edge.clone(), edge]).unwrap();
        assert_eq!(ledger_lines(ledger.path()).len(), 1);
    }

    #[test]
    fn same_ids_different_kind_is_a_new_edge() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path().join("ledger.jsonl"));
        ledger
            .append(&[(Kind::IndexDoc, EVT_A.into(), EVT_A.into())])
            .unwrap();
        ledger
            .append(&[(Kind::LessonCitation, EVT_A.into(), EVT_A.into())])
            .unwrap();
        assert_eq!(ledger_lines(ledger.path()).len(), 2);
    }

    /// A second appender on the same path (a later process) sees the first
    /// one's lines in its dedupe.
    #[test]
    fn duplicate_triple_from_an_earlier_appender_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        let edge = (Kind::IndexDoc, EVT_A.to_owned(), EVT_A.to_owned());
        Ledger::open(path.clone())
            .append(std::slice::from_ref(&edge))
            .unwrap();
        Ledger::open(path.clone()).append(&[edge]).unwrap();
        assert_eq!(ledger_lines(&path).len(), 1);
    }

    /// BZR-1243: the appender reads the file once. A truncation behind its
    /// back is not seen until a new appender opens the file.
    #[test]
    fn the_ledger_file_is_read_once_per_appender() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        let edge = (Kind::IndexDoc, EVT_A.to_owned(), EVT_A.to_owned());
        let ledger = Ledger::open(path.clone());
        ledger.append(std::slice::from_ref(&edge)).unwrap();
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(0)
            .unwrap();

        ledger.append(std::slice::from_ref(&edge)).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "",
            "the held set still has E"
        );

        Ledger::open(path.clone()).append(&[edge]).unwrap();
        assert_eq!(ledger_lines(&path).len(), 1);
    }

    /// BZR-1243: an edge is held only once its line is written and synced.
    #[test]
    fn a_failed_write_does_not_mark_its_edges_seen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        let failpoint = dir.path().join("failpoint-ledger-write");
        let edge = (Kind::IndexDoc, EVT_A.to_owned(), EVT_A.to_owned());
        let ledger = Ledger::open(path.clone());

        fs::write(&failpoint, b"").unwrap();
        assert!(ledger.append(std::slice::from_ref(&edge)).is_err());

        fs::remove_file(&failpoint).unwrap();
        ledger.append(std::slice::from_ref(&edge)).unwrap();
        assert_eq!(
            ledger_lines(&path),
            vec![format!(
                "{{\"schema_version\":\"provenance/1.0\",\"kind\":\"index_doc\",\"from\":\"{EVT_A}\",\"to\":\"{EVT_A}\"}}"
            )]
        );
    }

    #[test]
    fn empty_append_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path().join("provenance/ledger.jsonl"));
        ledger.append(&[]).unwrap();
        assert!(!dir.path().join("provenance").exists());
    }

    /// Appends from several threads at once all land, each as one whole line:
    /// the one shared appender serializes them, so no two writers land on one
    /// offset and no tail repair cuts another's line (BZR-1236).
    #[test]
    fn ledger_appends_from_many_threads_keep_every_line() {
        use std::sync::Barrier;
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path().join("provenance/ledger.jsonl"));
        let barrier = Arc::new(Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let ledger = ledger.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    for i in 0..100 {
                        let id = format!("evt_01ARZ3NDEKTSV4RRFFQ69G{t}{i:03}");
                        ledger.append(&[(Kind::IndexDoc, id.clone(), id)]).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let bytes = fs::read(ledger.path()).unwrap();
        let lines: Vec<&[u8]> = bytes
            .split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .collect();
        let valid = lines
            .iter()
            .filter(|l| {
                serde_json::from_slice::<VerifyLine>(l)
                    .is_ok_and(|v| matches!(classify(&v), LineClass::Good))
            })
            .count();
        assert_eq!(
            (lines.len(), valid),
            (800, 800),
            "8 threads x 100 distinct edges must leave 800 valid lines"
        );
    }

    /// A one-lesson file filed under `EVT_A`.
    fn lessons_file(cluster_key: &str, citations: &[&str]) -> LessonsFile {
        LessonsFile {
            last_updated: chrono::DateTime::from_timestamp(1_747_137_600, 0).unwrap(),
            prompt_version: "deterministic".into(),
            cluster_key: cluster_key.into(),
            citations: citations.iter().map(|s| (*s).to_owned()).collect(),
            lessons: vec![Lesson {
                id: EVT_A.into(),
                content: "prefer typed errors".into(),
                pinned: false,
            }],
        }
    }

    fn write_lessons(root: &AgentRoot, cluster_key: &str, citations: &[&str]) {
        fs::create_dir_all(root.semantic_dir()).unwrap();
        lessons::write_lessons_file(&root.lessons_md(), &lessons_file(cluster_key, citations))
            .unwrap();
    }

    fn write_sidecar(root: &AgentRoot, keys: &[&str]) {
        let sidecar = RecurrenceSidecar {
            // verify reads only `clusters`.
            schema_version: String::new(),
            clusters: keys
                .iter()
                .map(|k| ClusterCount {
                    skill_action: (*k).to_owned(),
                    count: 3,
                })
                .collect(),
        };
        fs::write(
            root.semantic_dir().join("recurrence_counts.json"),
            serde_json::to_string(&sidecar).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn lesson_edges_lists_citations_then_one_recurrence_edge() {
        let key = "rust::error_handling::axum_rejection";
        let file = lessons_file(key, &[EVT_A, EVT_B]);

        let lsn = format!("lsn_{EVT_A}");
        assert_eq!(
            lesson_edges(&file, true),
            vec![
                (Kind::LessonCitation, EVT_A.to_owned(), lsn.clone()),
                (Kind::LessonCitation, EVT_B.to_owned(), lsn),
                (Kind::Recurrence, EVT_A.to_owned(), key.to_owned()),
            ]
        );
    }

    #[test]
    fn lesson_edges_without_a_listed_cluster_has_no_recurrence_edge() {
        let file = lessons_file("rust::errors", &[EVT_A, EVT_B]);

        let lsn = format!("lsn_{EVT_A}");
        assert_eq!(
            lesson_edges(&file, false),
            vec![
                (Kind::LessonCitation, EVT_A.to_owned(), lsn.clone()),
                (Kind::LessonCitation, EVT_B.to_owned(), lsn),
            ]
        );
    }

    #[test]
    fn lesson_edges_of_a_file_without_lessons_is_empty() {
        let file = LessonsFile {
            lessons: Vec::new(),
            ..lessons_file("rust::errors", &[EVT_A])
        };

        assert_eq!(lesson_edges(&file, true), Vec::new());
    }

    // ── verify (BZR-148) ───────────────────────────────────────────────────

    fn sha256(bytes: &[u8]) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes).into()
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn edge(kind: &str, from: &str, to: &str) -> String {
        format!(
            r#"{{"schema_version":"provenance/1.0","kind":"{kind}","from":"{from}","to":"{to}"}}"#
        )
    }

    fn write_ledger(root: &AgentRoot, lines: &[String]) {
        let path = root.provenance_ledger();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body = lines.join("\n");
        body.push('\n');
        fs::write(path, body).unwrap();
    }

    fn write_events(root: &AgentRoot, ids: &[&str]) {
        let path = root.episodic_jsonl();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body: String = ids
            .iter()
            .map(|id| {
                format!(
                    r#"{{"schema_version":"1.0.0","id":"{id}","timestamp":"2025-05-13T12:00:00Z","pain":5.0,"importance":5.0,"pinned":false,"skill_action":"rust::errors","source_harness":"test","content":"c"}}"#
                ) + "\n"
            })
            .collect();
        fs::write(path, body).unwrap();
    }

    fn verify_ledger(lines: &[String], events: &[&str]) -> ProvenanceReport {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        write_events(&root, events);
        write_ledger(&root, lines);
        verify(&root).unwrap()
    }

    #[test]
    fn verify_missing_ledger_is_ok_with_empty_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let report = verify(&root).unwrap();
        assert_eq!(report.root, hex(&sha256(b"")));
        assert!(report.orphans.is_empty());
        assert!(report.missing.is_empty());
        assert!(report.corrupt_lines.is_empty());
        assert_eq!(report.skipped_unknown_kind, 0);
        assert!(
            !root.provenance_ledger().exists(),
            "verify must not create the ledger"
        );
    }

    #[test]
    fn verify_two_leaves_root_is_hash_of_concatenated_leaf_hashes() {
        assert!(EVT_A < EVT_B);
        let lsn = format!("lsn_{EVT_A}");
        // Written B first: leaf order is by sort, not by line order.
        let report = verify_ledger(
            &[
                edge("lesson_citation", EVT_B, &lsn),
                edge("lesson_citation", EVT_A, &lsn),
            ],
            &[EVT_A, EVT_B],
        );
        let mut cat = sha256(EVT_A.as_bytes()).to_vec();
        cat.extend_from_slice(&sha256(EVT_B.as_bytes()));
        assert_eq!(report.root, hex(&sha256(&cat)));
        assert!(report.orphans.is_empty());
        assert!(report.corrupt_lines.is_empty());
    }

    #[test]
    fn verify_edge_absent_from_jsonl_is_an_orphan_and_stays_in_root() {
        let lsn = format!("lsn_{EVT_A}");
        let lines = [
            edge("lesson_citation", EVT_A, &lsn),
            edge("lesson_citation", EVT_B, &lsn),
        ];
        let report = verify_ledger(&lines, &[EVT_A]);
        assert_eq!(
            report.orphans,
            vec![EdgeFault {
                line: 2,
                kind: "lesson_citation".into(),
                from: EVT_B.into(),
                to: lsn.clone(),
            }]
        );
        let with_both = verify_ledger(&lines, &[EVT_A, EVT_B]);
        assert!(with_both.orphans.is_empty());
        assert_eq!(report.root, with_both.root);
    }

    #[test]
    fn verify_uncited_citation_is_missing_not_orphan() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let key = "rust::errors";
        write_lessons(&root, key, &[EVT_A, EVT_B]);
        write_sidecar(&root, &[key]);
        write_events(&root, &[EVT_A, EVT_B]);
        let lsn = format!("lsn_{EVT_A}");
        write_ledger(
            &root,
            &[
                edge("lesson_citation", EVT_A, &lsn),
                edge("recurrence", EVT_A, key),
            ],
        );

        let report = verify(&root).unwrap();
        assert_eq!(
            report.missing,
            vec![EdgeFault {
                line: 0,
                kind: "lesson_citation".into(),
                from: EVT_B.into(),
                to: lsn,
            }]
        );
        assert!(report.orphans.is_empty());
    }

    #[test]
    fn verify_missing_recurrence_only_when_sidecar_names_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let key = "rust::errors";
        write_lessons(&root, key, &[EVT_A]);
        write_events(&root, &[EVT_A]);
        write_ledger(
            &root,
            &[edge("lesson_citation", EVT_A, &format!("lsn_{EVT_A}"))],
        );

        // No sidecar: no recurrence edge is expected.
        assert!(verify(&root).unwrap().missing.is_empty());
        // Unparseable sidecar: still none.
        fs::write(
            root.semantic_dir().join("recurrence_counts.json"),
            "{not json",
        )
        .unwrap();
        assert!(verify(&root).unwrap().missing.is_empty());
        // Sidecar names the key: one missing recurrence edge.
        write_sidecar(&root, &[key]);
        let missing = verify(&root).unwrap().missing;
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].kind, "recurrence");
        assert_eq!(missing[0].from, EVT_A);
        assert_eq!(missing[0].to, key);
    }

    #[test]
    fn verify_non_json_line_is_corrupt_and_left_out_of_root() {
        let a = edge("index_doc", EVT_A, EVT_A);
        let b = edge("index_doc", EVT_B, EVT_B);
        let report = verify_ledger(&[a.clone(), "not json".into(), b.clone()], &[EVT_A, EVT_B]);
        assert_eq!(report.corrupt_lines, vec![2]);
        assert_eq!(report.root, verify_ledger(&[a, b], &[EVT_A, EVT_B]).root);
    }

    #[test]
    fn verify_embedding_is_corrupt_and_unknown_kind_is_skipped() {
        let a = edge("index_doc", EVT_A, EVT_A);
        let baseline = verify_ledger(std::slice::from_ref(&a), &[EVT_A, EVT_B]);

        let report = verify_ledger(
            &[a.clone(), edge("embedding", EVT_B, EVT_B)],
            &[EVT_A, EVT_B],
        );
        assert_eq!(report.corrupt_lines, vec![2]);
        assert_eq!(report.root, baseline.root);

        let report = verify_ledger(&[a, edge("other", EVT_B, "x")], &[EVT_A, EVT_B]);
        assert!(report.corrupt_lines.is_empty());
        assert_eq!(report.skipped_unknown_kind, 1);
        assert_eq!(report.root, baseline.root);
    }

    #[test]
    fn verify_index_doc_with_different_to_is_corrupt() {
        let report = verify_ledger(&[edge("index_doc", EVT_A, EVT_B)], &[EVT_A, EVT_B]);
        assert_eq!(report.corrupt_lines, vec![1]);
        assert_eq!(report.root, hex(&sha256(b"")));
    }

    #[test]
    fn verify_wrong_schema_version_and_bad_lsn_are_corrupt() {
        let wrong_version = edge("index_doc", EVT_A, EVT_A).replace("provenance/1.0", "1.0.0");
        let bad_lsn = edge("lesson_citation", EVT_A, "lsn_nope");
        let report = verify_ledger(&[wrong_version, bad_lsn], &[EVT_A]);
        assert_eq!(report.corrupt_lines, vec![1, 2]);
    }

    #[test]
    fn verify_does_not_write_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        write_lessons(&root, "rust::errors", &[EVT_A, EVT_B]);
        write_ledger(&root, &["{\"torn".into()]);
        // Strip the trailing newline so the file ends in a torn tail.
        let path = root.provenance_ledger();
        let mut bytes = fs::read(&path).unwrap();
        bytes.pop();
        fs::write(&path, &bytes).unwrap();

        let report = verify(&root).unwrap();
        assert_eq!(report.corrupt_lines, vec![1]);
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    // ---- stored roots (DMD-125) ----

    /// A store whose ledger holds two edges and one stored root over them.
    fn store_with_one_root() -> (tempfile::TempDir, AgentRoot, Ledger) {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        let ledger = Ledger::open(root.provenance_ledger());
        ledger
            .append(&[
                (Kind::IndexDoc, EVT_A.into(), EVT_A.into()),
                (Kind::LessonCitation, EVT_A.into(), format!("lsn_{EVT_A}")),
            ])
            .unwrap();
        ledger.record_root(1_751_500_800).unwrap();
        (dir, root, ledger)
    }

    fn stored_lines(root: &AgentRoot) -> Vec<StoredRootLine> {
        fs::read_to_string(root.provenance_roots())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn roots_file_sits_beside_the_ledger() {
        let root = AgentRoot::new(Path::new("/p"));
        let ledger = Ledger::open(root.provenance_ledger());
        assert_eq!(ledger.roots_path(), root.provenance_roots());
    }

    #[test]
    fn record_root_line_bytes_are_exact() {
        let (_dir, root, _ledger) = store_with_one_root();
        let ledger_bytes = fs::read(root.provenance_ledger()).unwrap();
        let expected = format!(
            "{{\"schema_version\":\"provenance-root/1.3\",\"at\":\"2025-07-03T00:00:00Z\",\
             \"ledger_lines\":2,\"ledger_bytes\":{},\"ledger_sha256\":\"{}\",\"root\":\"{}\",\
             \"removals_lines\":0,\"removals_bytes\":0,\"removals_sha256\":\"{}\",\
             \"labels_lines\":0,\"labels_bytes\":0,\"labels_sha256\":\"{}\",\
             \"review_lines\":0,\"review_bytes\":0,\"review_sha256\":\"{}\"}}\n",
            ledger_bytes.len(),
            hex(&sha256(&ledger_bytes)),
            verify(&root).unwrap().root,
            hex(&sha256(b"")),
            hex(&sha256(b"")),
            hex(&sha256(b"")),
        );
        assert_eq!(
            fs::read_to_string(root.provenance_roots()).unwrap(),
            expected
        );
    }

    #[test]
    fn record_root_of_a_missing_ledger_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        Ledger::open(root.provenance_ledger())
            .record_root(0)
            .unwrap();
        assert!(!root.provenance_dir().exists());
    }

    #[test]
    fn record_root_twice_over_the_same_bytes_stores_one_line() {
        let (_dir, root, ledger) = store_with_one_root();
        ledger.record_root(1_751_500_900).unwrap();
        assert_eq!(stored_lines(&root).len(), 1);
    }

    #[test]
    fn record_root_appends_and_never_rewrites() {
        let (_dir, root, ledger) = store_with_one_root();
        let first = fs::read(root.provenance_roots()).unwrap();
        ledger
            .append(&[(Kind::IndexDoc, EVT_B.into(), EVT_B.into())])
            .unwrap();
        ledger.record_root(1_751_500_900).unwrap();
        let after = fs::read(root.provenance_roots()).unwrap();
        assert!(after.starts_with(&first));
        let lines = stored_lines(&root);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].ledger_lines, 3);
        assert_eq!(lines[1].root, verify(&root).unwrap().root);
    }

    #[test]
    fn record_root_covers_complete_lines_only() {
        let (_dir, root, ledger) = store_with_one_root();
        let before = fs::read(root.provenance_ledger()).unwrap();
        let mut torn = before.clone();
        torn.extend_from_slice(b"{\"schema_version\":\"prov");
        fs::write(root.provenance_ledger(), &torn).unwrap();
        ledger.record_root(1_751_500_900).unwrap();
        assert_eq!(stored_lines(&root).len(), 1, "same complete bytes");
        assert_eq!(stored_lines(&root)[0].ledger_bytes, before.len() as u64);
    }

    #[test]
    fn verify_roots_without_a_history_is_clean_and_empty() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path());
        write_ledger(&root, &[edge("index_doc", EVT_A, EVT_A)]);
        let report = verify_roots(&root).unwrap();
        assert!(report.is_ok());
        assert_eq!(report.stored, 0);
        assert_eq!(report.last, None);
    }

    #[test]
    fn verify_roots_accepts_edges_appended_after_the_stored_root() {
        let (_dir, root, ledger) = store_with_one_root();
        ledger
            .append(&[(Kind::IndexDoc, EVT_B.into(), EVT_B.into())])
            .unwrap();
        let report = verify_roots(&root).unwrap();
        assert!(report.is_ok(), "{report:?}");
        assert_eq!(report.stored, 1);
        assert_eq!(report.last.unwrap().ledger_lines, 2);
    }

    #[test]
    fn verify_roots_reports_an_edited_covered_line() {
        let (_dir, root, _ledger) = store_with_one_root();
        let path = root.provenance_ledger();
        let edited = fs::read_to_string(&path).unwrap().replacen(EVT_A, EVT_B, 1);
        fs::write(&path, edited).unwrap();
        let report = verify_roots(&root).unwrap();
        assert_eq!(report.faults.len(), 1, "{report:?}");
        assert_eq!(report.faults[0].line, 1);
        assert_eq!(report.faults[0].reason, RootMismatch::BytesChanged);
    }

    #[test]
    fn verify_roots_reports_reordered_lines_that_keep_the_merkle_root() {
        let (_dir, root, _ledger) = store_with_one_root();
        let before = verify(&root).unwrap().root;
        let path = root.provenance_ledger();
        let lines = ledger_lines(&path);
        write_ledger(&root, &[lines[1].clone(), lines[0].clone()]);
        assert_eq!(verify(&root).unwrap().root, before, "same leaves");
        let report = verify_roots(&root).unwrap();
        assert_eq!(report.faults[0].reason, RootMismatch::BytesChanged);
    }

    #[test]
    fn verify_roots_reports_a_truncated_ledger() {
        let (_dir, root, _ledger) = store_with_one_root();
        let path = root.provenance_ledger();
        let lines = ledger_lines(&path);
        write_ledger(&root, &lines[..1]);
        let report = verify_roots(&root).unwrap();
        assert_eq!(report.faults[0].reason, RootMismatch::LedgerShorter);
    }

    #[test]
    fn verify_roots_reports_an_edited_stored_root() {
        let (_dir, root, _ledger) = store_with_one_root();
        let path = root.provenance_roots();
        let mut line = stored_lines(&root).remove(0);
        line.root = hex(&sha256(b"forged"));
        fs::write(&path, serde_json::to_string(&line).unwrap() + "\n").unwrap();
        let report = verify_roots(&root).unwrap();
        assert_eq!(report.faults.len(), 1);
        assert_eq!(report.faults[0].reason, RootMismatch::RootChanged);
    }

    #[test]
    fn verify_roots_checks_every_stored_line_not_only_the_last() {
        let (_dir, root, ledger) = store_with_one_root();
        ledger
            .append(&[(Kind::IndexDoc, EVT_B.into(), EVT_B.into())])
            .unwrap();
        ledger.record_root(1_751_500_900).unwrap();
        // Edit the first line, then forge the last stored root to match.
        let path = root.provenance_ledger();
        let edited = fs::read_to_string(&path).unwrap().replacen(
            &format!("\"to\":\"{EVT_A}\""),
            &format!("\"to\":\"{EVT_A}\" "),
            1,
        );
        fs::write(&path, &edited).unwrap();
        let mut lines = stored_lines(&root);
        lines[1].ledger_bytes = edited.len() as u64;
        lines[1].ledger_sha256 = hex(&sha256(edited.as_bytes()));
        lines[1].root = root_of(edited.as_bytes());
        let body: String = lines
            .iter()
            .map(|l| serde_json::to_string(l).unwrap() + "\n")
            .collect();
        fs::write(root.provenance_roots(), body).unwrap();

        let report = verify_roots(&root).unwrap();
        assert_eq!(report.faults.len(), 1, "{report:?}");
        assert_eq!(report.faults[0].line, 1);
        assert_eq!(report.faults[0].reason, RootMismatch::BytesChanged);
    }

    #[test]
    fn verify_roots_skips_a_torn_tail_and_reports_a_corrupt_line() {
        let (_dir, root, _ledger) = store_with_one_root();
        let path = root.provenance_roots();
        let mut body = fs::read_to_string(&path).unwrap();
        body.insert_str(0, "not json\n");
        body.push_str("{\"schema_vers");
        fs::write(&path, &body).unwrap();
        let report = verify_roots(&root).unwrap();
        assert_eq!(report.corrupt_lines, vec![1]);
        assert!(report.faults.is_empty(), "{report:?}");
        assert_eq!(report.stored, 1);
    }

    // ---- signed roots (DMD-38) ----

    /// A store with a signing ledger: two edges, one signed root.
    fn signed_store() -> (tempfile::TempDir, AgentRoot, Ledger) {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path().join("project"));
        fs::create_dir_all(root.agent_dir()).unwrap();
        fs::create_dir_all(dir.path().join("home/.agent")).unwrap();
        let ledger = Ledger::open_signed(
            root.provenance_ledger(),
            dir.path().join("home/.agent/provenance_key.json"),
        );
        ledger
            .append(&[(Kind::IndexDoc, EVT_A.into(), EVT_A.into())])
            .unwrap();
        ledger.record_root(1_751_500_800).unwrap();
        (dir, root, ledger)
    }

    #[test]
    fn a_signed_root_line_is_1_3_with_a_signature_last() {
        let (dir, root, _ledger) = signed_store();
        let text = fs::read_to_string(root.provenance_roots()).unwrap();
        assert!(text.starts_with("{\"schema_version\":\"provenance-root/1.3\""));
        let sig_at = text
            .find(",\"signature\":{\"alg\":\"ed25519\",\"public_key\":\"")
            .unwrap();
        assert!(text[..sig_at].contains(&format!(
            "\"root\":\"{}\",\"removals_lines\":0,",
            verify(&root).unwrap().root
        )));
        assert!(text.ends_with("\"}}\n"));
        let line = stored_lines(&root).remove(0);
        let sig = line.signature.clone().unwrap();
        assert!(sig.verifies(&line.signed_bytes()));
        // The key was created in the daemon home, not in the project store.
        assert!(dir.path().join("home/.agent/provenance_key.json").exists());
        assert!(!root.agent_dir().join("provenance_key.json").exists());

        let report = verify_roots(&root).unwrap();
        assert!(report.is_ok(), "{report:?}");
        assert_eq!(report.signed, 1);
        assert_eq!(report.key_ids, vec![sig.key_id()]);
    }

    #[test]
    fn a_signed_root_edited_and_rehashed_fails_its_signature() {
        let (_dir, root, ledger) = signed_store();
        ledger
            .append(&[(Kind::IndexDoc, EVT_B.into(), EVT_B.into())])
            .unwrap();
        // Rewrite the ledger and recompute the stored line's hashes and root,
        // as someone without the key would. The signature no longer matches.
        let path = root.provenance_ledger();
        let edited = fs::read_to_string(&path).unwrap().replacen(EVT_A, EVT_B, 2);
        fs::write(&path, &edited).unwrap();
        let mut line = stored_lines(&root).remove(0);
        let covered = &edited.as_bytes()[..line.ledger_bytes as usize];
        line.ledger_sha256 = hex(&sha256(covered));
        line.root = root_of(covered);
        fs::write(
            root.provenance_roots(),
            serde_json::to_string(&line).unwrap() + "\n",
        )
        .unwrap();
        let report = verify_roots(&root).unwrap();
        assert_eq!(report.faults.len(), 1, "{report:?}");
        assert_eq!(report.faults[0].reason, RootMismatch::BadSignature);
    }

    #[test]
    fn an_unsigned_line_after_a_signed_one_is_a_fault() {
        let (_dir, root, _signed) = signed_store();
        let unsigned = Ledger::open(root.provenance_ledger());
        unsigned
            .append(&[(Kind::IndexDoc, EVT_B.into(), EVT_B.into())])
            .unwrap();
        unsigned.record_root(1_751_500_900).unwrap();
        let report = verify_roots(&root).unwrap();
        assert_eq!(report.stored, 2);
        assert_eq!(report.signed, 1);
        assert_eq!(report.faults.len(), 1, "{report:?}");
        assert_eq!(report.faults[0].line, 2);
        assert_eq!(report.faults[0].reason, RootMismatch::UnsignedAfterSigned);
    }

    #[test]
    fn old_unsigned_1_0_lines_before_signed_ones_are_not_faults() {
        let (_dir, root, _ledger) = store_with_one_root();
        // Rewrite the unsigned line as dreamd 1.4 stored it.
        let mut old = stored_lines(&root).remove(0);
        old.schema_version = ROOT_SCHEMA_VERSION_1_0.into();
        old.removals_lines = None;
        old.removals_bytes = None;
        old.removals_sha256 = None;
        old.labels_lines = None;
        old.labels_bytes = None;
        old.labels_sha256 = None;
        old.review_lines = None;
        old.review_bytes = None;
        old.review_sha256 = None;
        fs::write(
            root.provenance_roots(),
            serde_json::to_string(&old).unwrap() + "\n",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let signed = Ledger::open_signed(root.provenance_ledger(), dir.path().join("key.json"));
        signed
            .append(&[(Kind::IndexDoc, EVT_B.into(), EVT_B.into())])
            .unwrap();
        signed.record_root(1_751_500_900).unwrap();
        let report = verify_roots(&root).unwrap();
        assert!(report.is_ok(), "{report:?}");
        assert_eq!((report.stored, report.signed), (2, 1));
    }

    #[test]
    fn a_1_0_line_with_a_signature_or_an_unknown_key_is_corrupt() {
        let (_dir, root, _ledger) = signed_store();
        let mut line = stored_lines(&root).remove(0);
        line.schema_version = ROOT_SCHEMA_VERSION_1_0.into();
        let mut body = serde_json::to_string(&line).unwrap() + "\n";
        body.push_str(
            "{\"schema_version\":\"provenance-root/1.1\",\"at\":\"x\",\"ledger_lines\":0,\
             \"ledger_bytes\":0,\"ledger_sha256\":\"\",\"root\":\"\",\"extra\":1}\n",
        );
        fs::write(root.provenance_roots(), body).unwrap();
        let report = verify_roots(&root).unwrap();
        assert_eq!(report.corrupt_lines, vec![1, 2]);
    }

    #[test]
    fn a_bad_key_file_stores_the_root_unsigned_and_commits() {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path().join("project"));
        let key = dir.path().join("key.json");
        fs::write(&key, b"garbage").unwrap();
        let ledger = Ledger::open_signed(root.provenance_ledger(), key.clone());
        ledger
            .append(&[(Kind::IndexDoc, EVT_A.into(), EVT_A.into())])
            .unwrap();
        ledger.record_root(1_751_500_800).unwrap();
        let lines = stored_lines(&root);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].signature, None);
        assert_eq!(fs::read(&key).unwrap(), b"garbage", "never overwritten");
    }

    // ---- removal records (DMD-143) ----

    #[test]
    fn a_removal_record_is_signed_covered_and_listed() {
        let (_dir, root, ledger) = signed_store();
        let ledger_root = verify(&root).unwrap().root;
        ledger
            .record_removal(
                1_751_500_900,
                EVT_A,
                &ledger_root,
                &"cd".repeat(32),
                crate::labels::Label::LocalUnverified,
            )
            .unwrap();
        ledger.record_root(1_751_500_900).unwrap();

        let text = fs::read_to_string(root.provenance_removals()).unwrap();
        assert!(text.starts_with(&format!(
            "{{\"schema_version\":\"removal/1.1\",\"at\":\"2025-07-03T00:01:40Z\",\
             \"event_id\":\"{EVT_A}\",\"ledger_root\":\"{ledger_root}\",\
             \"receipt_sha256\":\"{}\",\"label\":\"local_unverified\",\"rank\":20,\"signature\":{{\"alg\":\"ed25519\"",
            "cd".repeat(32)
        )));
        let lines = stored_lines(&root);
        assert_eq!(lines.len(), 2, "a second root covers the record");
        assert_eq!(lines[1].removals_lines, Some(1));
        assert_eq!(lines[1].removals_bytes, Some(text.len() as u64));

        let removals = verify_removals(&root).unwrap();
        assert!(removals.is_ok(), "{removals:?}");
        assert_eq!(removals.records.len(), 1);
        assert_eq!(removals.records[0].record.event_id, EVT_A);
        assert!(verify_roots(&root).unwrap().is_ok());
    }

    #[test]
    fn a_deleted_removal_record_is_caught_by_the_stored_root() {
        let (_dir, root, ledger) = signed_store();
        let ledger_root = verify(&root).unwrap().root;
        ledger
            .record_removal(
                1_751_500_900,
                EVT_A,
                &ledger_root,
                &"cd".repeat(32),
                crate::labels::Label::LocalUnverified,
            )
            .unwrap();
        ledger.record_root(1_751_500_900).unwrap();
        fs::write(root.provenance_removals(), b"").unwrap();
        let report = verify_roots(&root).unwrap();
        assert_eq!(report.faults.len(), 1, "{report:?}");
        assert_eq!(report.faults[0].line, 2);
        assert_eq!(report.faults[0].reason, RootMismatch::RemovalsShorter);
    }

    #[test]
    fn an_edited_removal_record_fails_its_signature_and_the_root() {
        let (_dir, root, ledger) = signed_store();
        let ledger_root = verify(&root).unwrap().root;
        ledger
            .record_removal(
                1_751_500_900,
                EVT_A,
                &ledger_root,
                &"cd".repeat(32),
                crate::labels::Label::LocalUnverified,
            )
            .unwrap();
        ledger.record_root(1_751_500_900).unwrap();
        let path = root.provenance_removals();
        let edited = fs::read_to_string(&path).unwrap().replace(EVT_A, EVT_B);
        fs::write(&path, &edited).unwrap();

        let removals = verify_removals(&root).unwrap();
        assert_eq!(removals.faults, vec![(1, RemovalFault::BadSignature)]);
        let roots = verify_roots(&root).unwrap();
        assert_eq!(roots.faults[0].reason, RootMismatch::RemovalsChanged);
    }

    #[test]
    fn a_removal_record_whose_root_is_not_stored_is_flagged() {
        let (_dir, root, ledger) = signed_store();
        ledger
            .record_removal(
                1_751_500_900,
                EVT_A,
                &"00".repeat(32),
                &"cd".repeat(32),
                crate::labels::Label::LocalUnverified,
            )
            .unwrap();
        let removals = verify_removals(&root).unwrap();
        assert_eq!(removals.faults, vec![(1, RemovalFault::RootMismatch)]);
    }

    #[test]
    fn a_1_1_root_from_before_removal_records_is_not_a_fault() {
        let (_dir, root, _ledger) = signed_store();
        let mut line = stored_lines(&root).remove(0);
        line.removals_lines = None;
        line.removals_bytes = None;
        line.removals_sha256 = None;
        let dir = tempfile::tempdir().unwrap();
        let key = ProvenanceKey::load_or_create(&dir.path().join("k.json")).unwrap();
        line.signature = Some(key.sign(&line.signed_bytes()));
        fs::write(
            root.provenance_roots(),
            serde_json::to_string(&line).unwrap() + "\n",
        )
        .unwrap();
        assert!(verify_roots(&root).unwrap().is_ok());
    }

    #[test]
    fn a_new_appender_cuts_a_torn_roots_tail() {
        let (_dir, root, _ledger) = store_with_one_root();
        let path = root.provenance_roots();
        let clean = fs::read(&path).unwrap();
        let mut torn = clean.clone();
        torn.extend_from_slice(b"{\"sche");
        fs::write(&path, &torn).unwrap();
        let _again = Ledger::open(root.provenance_ledger());
        assert_eq!(fs::read(&path).unwrap(), clean);
    }

    // ---- label lines under the stored root (DMD-250) ----

    #[test]
    fn a_1_3_root_covers_the_label_lines() {
        let (_dir, root, ledger) = signed_store();
        let before = stored_lines(&root).len();
        let line = crate::labels::AppendEvidence::in_process().line(EVT_A, "t".into(), "h");
        let mut log = crate::labels::LabelLog::new(root.provenance_labels());
        log.append(&line).unwrap();
        ledger.record_root(1_751_500_900).unwrap();

        let text = fs::read(root.provenance_labels()).unwrap();
        let lines = stored_lines(&root);
        assert_eq!(lines.len(), before + 1, "a new label line is a new root");
        let last = lines.last().unwrap();
        assert_eq!(last.schema_version, "provenance-root/1.3");
        assert_eq!(last.labels_lines, Some(1));
        assert_eq!(last.labels_bytes, Some(text.len() as u64));
        assert_eq!(
            last.labels_sha256.as_deref(),
            Some(sha256_hex(&text).as_str())
        );
        assert!(last
            .signature
            .as_ref()
            .unwrap()
            .verifies(&last.signed_bytes()));

        // Nothing changed: no second line.
        ledger.record_root(1_751_501_000).unwrap();
        assert_eq!(stored_lines(&root).len(), before + 1);
        let report = verify_roots(&root).unwrap();
        assert!(report.is_ok(), "{report:?}");
    }

    /// A signed store with two label lines under its newest root.
    fn store_with_labels() -> (tempfile::TempDir, AgentRoot, Ledger) {
        let (dir, root, ledger) = signed_store();
        let mut log = crate::labels::LabelLog::new(root.provenance_labels());
        for id in [EVT_A, EVT_B] {
            let line = crate::labels::AppendEvidence::in_process().line(id, "t".into(), "h");
            log.append(&line).unwrap();
        }
        ledger.record_root(1_751_500_900).unwrap();
        assert!(verify_roots(&root).unwrap().is_ok());
        (dir, root, ledger)
    }

    fn label_reasons(root: &AgentRoot) -> Vec<RootMismatch> {
        verify_roots(root)
            .unwrap()
            .faults
            .into_iter()
            .map(|f| f.reason)
            .collect()
    }

    #[test]
    fn verify_roots_reports_an_edited_label_line() {
        // DMD-252: the same check removal records get.
        let (_dir, root, _ledger) = store_with_labels();
        let path = root.provenance_labels();
        let text = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            text.replacen("\"claimed_harness\":\"h\"", "\"claimed_harness\":\"x\"", 1),
        )
        .unwrap();
        assert_eq!(label_reasons(&root), vec![RootMismatch::LabelsChanged]);
    }

    #[test]
    fn verify_roots_reports_a_deleted_label_line() {
        let (_dir, root, _ledger) = store_with_labels();
        let path = root.provenance_labels();
        let text = fs::read_to_string(&path).unwrap();
        let first = text.split_inclusive('\n').next().unwrap().to_owned();
        fs::write(&path, first).unwrap();
        assert_eq!(label_reasons(&root), vec![RootMismatch::LabelsShorter]);
        fs::remove_file(&path).unwrap();
        assert_eq!(label_reasons(&root), vec![RootMismatch::LabelsShorter]);
    }

    #[test]
    fn label_lines_appended_after_a_root_are_not_faults() {
        let (_dir, root, _ledger) = store_with_labels();
        let mut log = crate::labels::LabelLog::new(root.provenance_labels());
        let line = crate::labels::AppendEvidence::in_process().line(EVT_A, "t".into(), "h");
        log.append(&line).unwrap();
        assert!(verify_roots(&root).unwrap().is_ok());
    }

    #[test]
    fn a_torn_label_line_is_not_covered() {
        let (_dir, root, ledger) = signed_store();
        fs::write(root.provenance_labels(), b"{\"schema_version\":\"lab").unwrap();
        ledger.record_root(1_751_500_900).unwrap();
        let last = stored_lines(&root).pop().unwrap();
        assert_eq!(last.labels_lines, Some(0));
        assert_eq!(last.labels_bytes, Some(0));
    }

    #[test]
    fn a_1_1_line_still_reads_and_a_1_1_line_with_label_keys_is_corrupt() {
        let (_dir, root, _ledger) = store_with_one_root();
        let mut old = stored_lines(&root).remove(0);
        old.schema_version = ROOT_SCHEMA_VERSION_1_1.into();
        old.review_lines = None;
        old.review_bytes = None;
        old.review_sha256 = None;
        let with_labels = serde_json::to_string(&old).unwrap();
        old.labels_lines = None;
        old.labels_bytes = None;
        old.labels_sha256 = None;
        let plain = serde_json::to_string(&old).unwrap();
        fs::write(root.provenance_roots(), format!("{plain}\n{with_labels}\n")).unwrap();
        let report = verify_roots(&root).unwrap();
        assert_eq!(report.stored, 1);
        assert_eq!(report.corrupt_lines, vec![2]);
    }

    #[test]
    fn a_1_2_line_still_reads_and_a_1_2_line_with_review_keys_is_corrupt() {
        // DMD-129: a root stored before review.jsonl existed stays readable.
        let (_dir, root, _ledger) = store_with_one_root();
        let mut old = stored_lines(&root).remove(0);
        old.schema_version = ROOT_SCHEMA_VERSION_1_2.into();
        let with_review = serde_json::to_string(&old).unwrap();
        old.review_lines = None;
        old.review_bytes = None;
        old.review_sha256 = None;
        let plain = serde_json::to_string(&old).unwrap();
        fs::write(root.provenance_roots(), format!("{plain}\n{with_review}\n")).unwrap();
        let report = verify_roots(&root).unwrap();
        assert_eq!(report.stored, 1);
        assert_eq!(report.corrupt_lines, vec![2]);
        assert!(report.faults.is_empty(), "{report:?}");
    }

    #[test]
    fn a_1_3_root_covers_the_review_lines_and_catches_an_edit() {
        let (_dir, root, ledger) = signed_store();
        let line = "{\"schema_version\":\"review/1.0\",\"at\":\"t\",\"decision\":\"held\"}\n";
        fs::write(root.provenance_review(), line).unwrap();
        ledger.record_root(1_751_500_900).unwrap();
        let last = stored_lines(&root).pop().unwrap();
        assert_eq!(last.review_lines, Some(1));
        assert_eq!(last.review_bytes, Some(line.len() as u64));
        assert!(verify_roots(&root).unwrap().is_ok());

        // Appending is fine; editing or cutting a covered line is not.
        fs::write(root.provenance_review(), format!("{line}{line}")).unwrap();
        assert!(verify_roots(&root).unwrap().is_ok());
        fs::write(root.provenance_review(), line.replace("held", "gone")).unwrap();
        let reasons: Vec<_> = verify_roots(&root)
            .unwrap()
            .faults
            .into_iter()
            .map(|f| f.reason)
            .collect();
        assert_eq!(reasons, [RootMismatch::ReviewChanged]);
        fs::write(root.provenance_review(), b"").unwrap();
        let reasons: Vec<_> = verify_roots(&root)
            .unwrap()
            .faults
            .into_iter()
            .map(|f| f.reason)
            .collect();
        assert_eq!(reasons, [RootMismatch::ReviewShorter]);
    }
}

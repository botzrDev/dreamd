//! Trust label evidence, recorded when an event is written (DMD-250).
//!
//! A trust label says which channel a memory came through. It says nothing
//! about whether the memory is true. This module records the evidence for
//! one event at append; the label of a lesson or index entry is computed at
//! recall from its sources (DMD-251) and is never stored.
//!
//! One append-only file: `<project>/.agent/.dreamd/provenance/labels.jsonl`,
//! one line per event, written by the coordinator right after the event's own
//! line is durable, under the same project writer lock. It is not
//! `AGENT_LEARNINGS.jsonl`, which is committed and whose schema SPEC.md
//! freezes, and it is never committed.
//!
//! The label comes only from evidence the daemon observes itself: the channel
//! the write arrived on. A caller's fields never raise it: not
//! `source_harness`, not an `x_trust` field, not a label in the body. A caller
//! may lower its own label with `trust_cap`, and that is always honoured.
//! `claimed_harness`, `project_token` and `content_origin` are kept beside the
//! label and never ranked.
//!
//! No write is ever refused because of a label. A `trust_cap` or
//! `content_origin` this version does not know reads as `unknown`, and a
//! label line that cannot be written is a warning: the event stays written
//! and reads as `unknown` until a later check names it.
//!
//! Stores written before labels existed are migrated by
//! [`migrate_to_legacy`]: each live event with no label line that is older
//! than the first event labelled at append gets one `legacy` line. The
//! coordinator runs it when it opens a store under the writer lock, and
//! `dreamd labels migrate [--dry-run]` runs it by hand. It is idempotent and
//! resumable, and it writes only `labels.jsonl`.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::episodic::{self, EpisodicError};
use crate::layout::AgentRoot;

/// The label file's name under `provenance/`.
pub const LABELS_FILE_NAME: &str = "labels.jsonl";

/// The `schema_version` of one line of [`LABELS_FILE_NAME`].
pub const LABEL_SCHEMA_VERSION: &str = "label/1.0";

/// A trust label, ordered by rank: `Unknown < Legacy < … < Daemon`.
///
/// Ranks are spaced by 10 so new labels can fit between them, and they are
/// never renumbered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Label {
    /// No origin the daemon can check. The bottom.
    Unknown,
    /// Written before labels existed: set only by the migration.
    Legacy,
    /// Came through a same-user channel the daemon checks (peer UID on Unix,
    /// the bearer token off Unix, or an in-process write), but not from a
    /// registered client.
    LocalUnverified,
    /// Came from a client the owner registered, proven per request: a valid
    /// per-client HMAC with a fresh counter (DMD-253, [`crate::clients`]).
    RegisteredClient,
    /// Written by dreamd itself.
    Daemon,
}

impl Label {
    /// Every label, lowest first.
    pub const ALL: [Label; 5] = [
        Label::Unknown,
        Label::Legacy,
        Label::LocalUnverified,
        Label::RegisteredClient,
        Label::Daemon,
    ];

    /// The label's name on the wire and on disk.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Label::Unknown => "unknown",
            Label::Legacy => "legacy",
            Label::LocalUnverified => "local_unverified",
            Label::RegisteredClient => "registered_client",
            Label::Daemon => "daemon",
        }
    }

    /// The label's rank: 0, 10, 20, 30, 40.
    #[must_use]
    pub fn rank(self) -> u32 {
        match self {
            Label::Unknown => 0,
            Label::Legacy => 10,
            Label::LocalUnverified => 20,
            Label::RegisteredClient => 30,
            Label::Daemon => 40,
        }
    }

    /// The label named `name`, or `None` for a name this version does not
    /// know.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Label> {
        Label::ALL.into_iter().find(|l| l.as_str() == name)
    }

    /// The label a stored line names (DMD-251): `name` when this version
    /// knows it, else the highest label at or below `rank`, else `unknown`.
    /// A newer dreamd's label is never read as higher than its rank.
    #[must_use]
    pub fn from_stored(name: Option<&str>, rank: Option<u32>) -> Label {
        if let Some(label) = name.and_then(Label::from_name) {
            return label;
        }
        rank.map_or(Label::Unknown, |r| {
            Label::ALL
                .into_iter()
                .rev()
                .find(|l| l.rank() <= r)
                .unwrap_or(Label::Unknown)
        })
    }

    /// The label a caller's `trust_cap` names. A name this version does not
    /// know is `unknown`, the lowest, so a cap can never be read as higher
    /// than the caller meant and is never refused.
    #[must_use]
    pub fn from_cap(name: &str) -> Label {
        Label::from_name(name.trim()).unwrap_or(Label::Unknown)
    }
}

impl std::fmt::Display for Label {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The channel an event arrived on, as the daemon observed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    /// dreamd's own code wrote the record.
    Daemon,
    /// The daemon's Unix socket, after the peer UID check.
    UnixSocket,
    /// The daemon's loopback TCP listener, after the bearer token check (off
    /// Unix).
    LoopbackBearer,
    /// A process that holds the project writer lock and writes in-process
    /// (`dreamd mcp` with no daemon, `dreamd setup`).
    InProcess,
    /// The migration of a store written before labels existed.
    Migration,
}

impl Channel {
    /// The label this channel earns with no per-client key. A valid client
    /// MAC on a same-user channel earns `registered_client` instead
    /// ([`AppendEvidence::label`]).
    #[must_use]
    pub fn label(self) -> Label {
        match self {
            Channel::Daemon => Label::Daemon,
            Channel::UnixSocket | Channel::LoopbackBearer | Channel::InProcess => {
                Label::LocalUnverified
            }
            Channel::Migration => Label::Legacy,
        }
    }

    /// The channel's name on disk.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Daemon => "daemon",
            Channel::UnixSocket => "unix_socket",
            Channel::LoopbackBearer => "loopback_bearer",
            Channel::InProcess => "in_process",
            Channel::Migration => "migration",
        }
    }

    /// The channel the daemon's HTTP API serves on this target: the Unix
    /// socket, or loopback TCP with the bearer token.
    #[must_use]
    pub fn daemon_api() -> Channel {
        #[cfg(unix)]
        {
            Channel::UnixSocket
        }
        #[cfg(not(unix))]
        {
            Channel::LoopbackBearer
        }
    }
}

/// What the daemon knows of the project token (DMD-131) for this write. Kept
/// beside the label; it never raises it, since every harness in the project
/// shares the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectTokenEvidence {
    /// The request carried the project's token and it matched.
    Ok,
    /// No token was checked: an in-process write or the migration.
    NotChecked,
}

/// Where the caller says the content came from. Caller-asserted: kept beside
/// the label and never ranked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentOrigin {
    User,
    Model,
    ToolOutput,
    Web,
    File,
    Unknown,
}

impl ContentOrigin {
    /// The origin a caller named. A name this version does not know is
    /// `unknown`; it is never refused.
    #[must_use]
    pub fn from_caller(name: &str) -> ContentOrigin {
        match name.trim() {
            "user" => ContentOrigin::User,
            "model" => ContentOrigin::Model,
            "tool_output" => ContentOrigin::ToolOutput,
            "web" => ContentOrigin::Web,
            "file" => ContentOrigin::File,
            _ => ContentOrigin::Unknown,
        }
    }
}

/// The evidence for one append, gathered by whoever received it and handed
/// to the coordinator with the learning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendEvidence {
    pub channel: Channel,
    pub project_token: ProjectTokenEvidence,
    /// The peer's process id, when the transport reports one. Recorded for
    /// forensics; it never raises a label.
    pub peer_pid: Option<i32>,
    /// The caller's own cap. Only ever lowers the label.
    pub trust_cap: Option<Label>,
    pub content_origin: Option<ContentOrigin>,
    /// The caller's registered-client proof and the hash of the body it came
    /// with, as received (DMD-253). Unchecked until the writer checks it.
    pub client_claim: Option<Box<crate::clients::ClientClaim>>,
    /// The writer's check of `client_claim`. Only a coordinator that records
    /// labels sets it, just before it writes the line.
    pub client: Option<Box<crate::clients::ClientEvidence>>,
}

impl AppendEvidence {
    /// A write by a process that holds the writer lock itself: no token, no
    /// peer, no caller fields.
    #[must_use]
    pub fn in_process() -> Self {
        Self::on(Channel::InProcess, ProjectTokenEvidence::NotChecked)
    }

    /// A write that arrived on `channel` with `project_token`, with no peer
    /// and no caller fields yet.
    #[must_use]
    pub fn on(channel: Channel, project_token: ProjectTokenEvidence) -> Self {
        Self {
            channel,
            project_token,
            peer_pid: None,
            trust_cap: None,
            content_origin: None,
            client_claim: None,
            client: None,
        }
    }

    /// The same evidence with the caller's `trust_cap` and `content_origin`,
    /// as sent. Unknown names read as `unknown`; nothing is refused.
    #[must_use]
    pub fn with_caller(mut self, trust_cap: Option<&str>, content_origin: Option<&str>) -> Self {
        self.trust_cap = trust_cap.map(Label::from_cap);
        self.content_origin = content_origin.map(ContentOrigin::from_caller);
        self
    }

    /// The same evidence with the caller's registered-client proof, as
    /// received (DMD-253). It raises nothing until the writer checks it.
    #[must_use]
    pub fn with_client(mut self, claim: Option<crate::clients::ClientClaim>) -> Self {
        self.client_claim = claim.map(Box::new);
        self
    }

    /// The event's label: the channel's label, or `registered_client` when a
    /// same-user channel carried a client MAC the writer checked as valid and
    /// fresh (DMD-253), lowered to `trust_cap` when the caller sent one.
    /// Nothing the caller says about itself raises it.
    #[must_use]
    pub fn label(&self) -> Label {
        let same_user = matches!(
            self.channel,
            Channel::UnixSocket | Channel::LoopbackBearer | Channel::InProcess
        );
        let checked = self
            .client
            .as_ref()
            .is_some_and(|c| c.check == crate::clients::ClientCheck::Ok);
        let earned = if same_user && checked {
            Label::RegisteredClient
        } else {
            self.channel.label()
        };
        match self.trust_cap {
            Some(cap) => earned.min(cap),
            None => earned,
        }
    }

    /// The label line for `event_id`, written at `at` (RFC 3339 UTC), with
    /// the caller's `claimed_harness`.
    #[must_use]
    pub fn line(&self, event_id: &str, at: String, claimed_harness: &str) -> LabelLine {
        let label = self.label();
        let client = self.client.as_deref();
        LabelLine {
            schema_version: LABEL_SCHEMA_VERSION.to_owned(),
            event_id: event_id.to_owned(),
            at,
            label: label.as_str().to_owned(),
            rank: label.rank(),
            channel: self.channel,
            project_token: self.project_token,
            claimed_harness: claimed_harness.to_owned(),
            content_origin: self.content_origin,
            trust_cap: self.trust_cap.map(|c| c.as_str().to_owned()),
            peer_pid: self.peer_pid,
            client_id: client.map(|c| c.client_id.clone()),
            client_name: client.and_then(|c| c.name.clone()),
            client_counter: client.map(|c| c.counter),
            client_check: client.map(|c| c.check),
            harness_mismatch: client
                .filter(|c| c.check == crate::clients::ClientCheck::Ok)
                .and_then(|c| c.name.as_deref())
                .map(|name| name != claimed_harness.trim()),
        }
    }
}

/// One line of `labels.jsonl`. Field order is the key order on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelLine {
    /// [`LABEL_SCHEMA_VERSION`].
    pub schema_version: String,
    /// The event this line labels.
    pub event_id: String,
    /// When the line was written, RFC 3339 UTC to the second.
    pub at: String,
    /// The label's name. A reader that does not know it uses `rank`.
    pub label: String,
    /// The label's rank.
    pub rank: u32,
    pub channel: Channel,
    pub project_token: ProjectTokenEvidence,
    /// The caller's `source_harness`, as sent. Never checked, never ranked.
    pub claimed_harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_origin: Option<ContentOrigin>,
    /// The caller's cap, when it sent one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_cap: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_pid: Option<i32>,
    /// The registered client id the append was signed as (DMD-253), whether
    /// or not it checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// The name that client was registered with, when its key was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    /// The counter the append was signed with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_counter: Option<u64>,
    /// How the client MAC checked: `ok`, `invalid`, `replayed`, `revoked` or
    /// `unknown_client`. Absent when the append was not signed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_check: Option<crate::clients::ClientCheck>,
    /// With a valid client MAC: whether the registered name differs from the
    /// caller's `claimed_harness`. Recorded, never ranked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_mismatch: Option<bool>,
}

/// The fields of a label line [`migrate_to_legacy`] needs. Lenient, so a line
/// a newer dreamd wrote still counts.
#[derive(Deserialize)]
struct LabelledEvent {
    event_id: String,
    channel: String,
}

/// Errors from writing or migrating label lines.
#[derive(Debug, thiserror::Error)]
pub enum LabelError {
    #[error("labels io: {0}")]
    Io(#[from] io::Error),
    #[error("labels encode: {0}")]
    Encode(#[from] serde_json::Error),
    #[error("labels: episodic log: {0}")]
    Episodic(#[from] EpisodicError),
}

/// The coordinator's appender for `labels.jsonl`. The coordinator is an
/// actor, so appends are already serialized; the writer lock keeps other
/// processes out.
#[derive(Debug)]
pub struct LabelLog {
    path: PathBuf,
    /// Opened with `O_APPEND` on the first line.
    file: Option<File>,
}

impl LabelLog {
    /// An appender for the label file at `path`. Opens nothing yet.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path, file: None }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append `line` and sync it. On an error the fd is dropped, so the next
    /// append opens the file again.
    pub fn append(&mut self, line: &LabelLine) -> Result<(), LabelError> {
        let mut out = serde_json::to_vec(line)?;
        out.push(b'\n');
        let result = self.write(&out);
        if result.is_err() {
            self.file = None;
        }
        result
    }

    fn write(&mut self, out: &[u8]) -> Result<(), LabelError> {
        if self.file.is_none() {
            self.file = Some(open_append(&self.path)?);
        }
        let file = self.file.as_mut().expect("opened above");
        file.write_all(out)?;
        file.sync_data()?;
        Ok(())
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new().append(true).create(true).open(path)
}

/// What [`migrate_to_legacy`] found, and on a real run, wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    /// Records in `AGENT_LEARNINGS.jsonl`.
    pub live_events: usize,
    /// Of those, the ones that already have a label line.
    pub already_labelled: usize,
    /// The ones given (or, on a dry run, to be given) a `legacy` line.
    pub migrated: usize,
    /// Unlabelled events newer than the first event labelled at append. They
    /// were not written before labels existed, so they are left unlabelled
    /// and read as `unknown`.
    pub left_unlabelled: usize,
    /// Nothing was written.
    pub dry_run: bool,
}

/// Give each live event written before labels existed one `legacy` label
/// line (DMD-250). With `dry_run`, count and write nothing.
///
/// An event counts as written before labels existed when it has no label
/// line and its id sorts before the first event labelled at append (any
/// line whose channel is not `migration`). Event ids are time-ordered, so a
/// later event that lost its label line (a failed write, or a dreamd from
/// before labels run on the store in between) stays unlabelled and reads as
/// `unknown`, never `legacy`.
///
/// Idempotent and resumable: an event that has a line is skipped, so a run
/// cut short is finished by the next. Writes only `labels.jsonl`, never a
/// committed file. A real run must hold the project writer lock.
pub fn migrate_to_legacy(
    agent_root: &AgentRoot,
    now_sec: i64,
    dry_run: bool,
) -> Result<MigrationReport, LabelError> {
    let path = agent_root.provenance_labels();
    let existing = read_lines(&path)?;
    let mut labelled: HashSet<String> = HashSet::new();
    let mut cutoff: Option<String> = None;
    for line in existing {
        if line.channel != Channel::Migration.as_str()
            && cutoff.as_ref().is_none_or(|c| line.event_id < *c)
        {
            cutoff = Some(line.event_id.clone());
        }
        labelled.insert(line.event_id);
    }

    let records = episodic::read_all(&agent_root.episodic_jsonl())?;
    let mut report = MigrationReport {
        live_events: records.len(),
        dry_run,
        ..MigrationReport::default()
    };
    let at = rfc3339(now_sec);
    let evidence = AppendEvidence::on(Channel::Migration, ProjectTokenEvidence::NotChecked);
    let mut out = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for record in &records {
        let id = record.id.as_str();
        if labelled.contains(id) {
            report.already_labelled += 1;
            continue;
        }
        if !seen.insert(id) {
            // The same id twice in the log is one event.
            continue;
        }
        if cutoff.as_ref().is_some_and(|c| id >= c.as_str()) {
            report.left_unlabelled += 1;
            continue;
        }
        report.migrated += 1;
        if !dry_run {
            serde_json::to_writer(
                &mut out,
                &evidence.line(id, at.clone(), &record.source_harness),
            )?;
            out.push(b'\n');
        }
    }

    if !dry_run && !out.is_empty() {
        // The writer lock is held: a torn final line is a crashed writer's,
        // and appending after it would join the two.
        crate::provenance::cut_torn_tail(&path)?;
        let mut file = open_append(&path)?;
        file.write_all(&out)?;
        file.sync_data()?;
    }
    Ok(report)
}

/// The well-formed, complete lines of the label file. A missing file has
/// none; a line that does not parse is skipped here ([`verify_labels_in`]
/// reports it).
fn read_lines(path: &Path) -> Result<Vec<LabelledEvent>, LabelError> {
    let bytes = crate::provenance::read_or_empty(path)?;
    let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    Ok(bytes[..end]
        .split(|b| *b == b'\n')
        .filter_map(|raw| serde_json::from_slice::<LabelledEvent>(raw).ok())
        .collect())
}

/// Every complete, well-formed label line in `path`, in file order.
pub fn read_label_lines(path: &Path) -> Result<Vec<LabelLine>, LabelError> {
    let bytes = crate::provenance::read_or_empty(path)?;
    let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    Ok(bytes[..end]
        .split(|b| *b == b'\n')
        .filter_map(|raw| serde_json::from_slice::<LabelLine>(raw).ok())
        .collect())
}

/// One label line as [`verify_labels_in`] read it. Lenient: a channel, label
/// or key a newer dreamd writes still reads, by its stored rank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelEntry {
    /// 1-based line in `labels.jsonl`.
    pub line: u64,
    pub event_id: String,
    /// The label the line names, read by [`Label::from_stored`].
    pub label: Label,
    /// The channel as written.
    pub channel: String,
    /// The caller's `source_harness`, as written.
    pub claimed_harness: String,
    /// The client id and counter of a line whose client MAC checked `ok`
    /// (DMD-253).
    pub client: Option<(String, u64)>,
    /// The line records a registered name that differs from the claimed
    /// harness.
    pub harness_mismatch: bool,
}

/// The keys of a label line [`verify_labels_in`] checks.
#[derive(Deserialize)]
struct CheckedLine {
    schema_version: String,
    event_id: String,
    at: String,
    label: String,
    rank: u32,
    channel: String,
    claimed_harness: String,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_counter: Option<u64>,
    #[serde(default)]
    client_check: Option<String>,
    #[serde(default)]
    harness_mismatch: Option<bool>,
}

/// Result of [`verify_labels_in`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LabelsReport {
    /// Every well-formed line, in file order.
    pub entries: Vec<LabelEntry>,
    /// Lines that are not a label line, or whose `rank` is not the rank of
    /// the label they name (`corrupt_label`). An unterminated final fragment
    /// (a torn write the next writer cuts) is not counted.
    pub corrupt_lines: Vec<u64>,
}

impl LabelsReport {
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.corrupt_lines.is_empty()
    }
}

/// Check every line of the label file at `path` (DMD-252): it parses as a
/// `label/1.x` line with an event id, and the rank of a label this version
/// knows is that label's rank. A label name this version does not know is
/// not a fault: it reads by its rank, as recall reads it. Read-only, needs
/// no project and no key: label lines carry no signature of their own. The
/// stored roots cover the file ([`crate::provenance::verify_roots_in`]), so
/// a covered line that was edited or deleted is reported there. A missing
/// file is an empty, clean report.
pub fn verify_labels_in(path: &Path) -> Result<LabelsReport, LabelError> {
    let bytes = crate::provenance::read_or_empty(path)?;
    let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let mut report = LabelsReport::default();
    for (idx, raw) in bytes[..end].split(|b| *b == b'\n').enumerate() {
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let line = idx as u64 + 1;
        let checked = serde_json::from_slice::<CheckedLine>(raw).ok().filter(|l| {
            l.schema_version.starts_with("label/1.")
                && !l.event_id.is_empty()
                && !l.at.is_empty()
                && Label::from_name(&l.label).is_none_or(|known| known.rank() == l.rank)
        });
        match checked {
            Some(l) => report.entries.push(LabelEntry {
                line,
                client: match (&l.client_id, l.client_counter, l.client_check.as_deref()) {
                    (Some(id), Some(counter), Some("ok")) => Some((id.clone(), counter)),
                    _ => None,
                },
                harness_mismatch: l.harness_mismatch == Some(true),
                label: Label::from_stored(Some(&l.label), Some(l.rank)),
                event_id: l.event_id,
                channel: l.channel,
                claimed_harness: l.claimed_harness,
            }),
            None => report.corrupt_lines.push(line),
        }
    }
    Ok(report)
}

/// The label of event `event_id` (DMD-251): the lowest label its label lines
/// name, or `unknown` when it has none or the file cannot be read.
#[must_use]
pub fn label_of(agent_root: &AgentRoot, event_id: &str) -> Label {
    read_label_lines(&agent_root.provenance_labels())
        .unwrap_or_default()
        .into_iter()
        .filter(|l| l.event_id == event_id)
        .map(|l| Label::from_stored(Some(&l.label), Some(l.rank)))
        .min()
        .unwrap_or(Label::Unknown)
}

/// `now_sec` as RFC 3339 UTC to the second.
#[must_use]
pub fn rfc3339(now_sec: i64) -> String {
    chrono::DateTime::from_timestamp(now_sec, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_order_and_names_round_trip() {
        let ranks: Vec<u32> = Label::ALL.iter().map(|l| l.rank()).collect();
        assert_eq!(ranks, vec![0, 10, 20, 30, 40]);
        for pair in Label::ALL.windows(2) {
            assert!(pair[0] < pair[1]);
        }
        for l in Label::ALL {
            assert_eq!(Label::from_name(l.as_str()), Some(l));
        }
        assert_eq!(Label::from_name("trusted"), None);
    }

    #[test]
    fn channels_pick_labels_from_what_the_daemon_observed() {
        assert_eq!(Channel::Daemon.label(), Label::Daemon);
        assert_eq!(Channel::UnixSocket.label(), Label::LocalUnverified);
        assert_eq!(Channel::LoopbackBearer.label(), Label::LocalUnverified);
        assert_eq!(Channel::InProcess.label(), Label::LocalUnverified);
        assert_eq!(Channel::Migration.label(), Label::Legacy);
    }

    #[test]
    fn a_cap_lowers_and_never_raises() {
        let socket = AppendEvidence::on(Channel::UnixSocket, ProjectTokenEvidence::Ok);
        assert_eq!(socket.label(), Label::LocalUnverified);
        for (cap, want) in [
            ("unknown", Label::Unknown),
            ("legacy", Label::Legacy),
            ("local_unverified", Label::LocalUnverified),
            // Above the channel's label: the cap cannot raise it.
            ("registered_client", Label::LocalUnverified),
            ("daemon", Label::LocalUnverified),
            // A name this version does not know is the lowest.
            ("trusted", Label::Unknown),
            ("", Label::Unknown),
        ] {
            let e = socket.clone().with_caller(Some(cap), None);
            assert_eq!(e.label(), want, "cap {cap:?}");
        }
    }

    #[test]
    fn only_a_checked_client_on_a_same_user_channel_is_registered_client() {
        use crate::clients::{ClientCheck, ClientEvidence};
        let checked = |check| {
            Some(Box::new(ClientEvidence {
                client_id: "cli_0123456789abcdef".into(),
                name: Some("claude-code".into()),
                counter: 1,
                check,
            }))
        };
        for channel in [
            Channel::UnixSocket,
            Channel::LoopbackBearer,
            Channel::InProcess,
        ] {
            let mut e = AppendEvidence::on(channel, ProjectTokenEvidence::Ok);
            e.client = checked(ClientCheck::Ok);
            assert_eq!(e.label(), Label::RegisteredClient, "{channel:?}");
            for bad in [
                ClientCheck::Invalid,
                ClientCheck::Replayed,
                ClientCheck::Revoked,
                ClientCheck::UnknownClient,
            ] {
                e.client = checked(bad);
                assert_eq!(e.label(), Label::LocalUnverified, "{bad:?}");
            }
            // An unchecked claim raises nothing.
            e.client = None;
            assert_eq!(e.label(), Label::LocalUnverified);
        }
        // The migration and daemon channels keep their own labels.
        let mut m = AppendEvidence::on(Channel::Migration, ProjectTokenEvidence::NotChecked);
        m.client = checked(ClientCheck::Ok);
        assert_eq!(m.label(), Label::Legacy);
        // A cap still lowers it.
        let mut capped = AppendEvidence::in_process().with_caller(Some("unknown"), None);
        capped.client = checked(ClientCheck::Ok);
        assert_eq!(capped.label(), Label::Unknown);
        // The line records the client and the harness check.
        let mut e = AppendEvidence::in_process();
        e.client = checked(ClientCheck::Ok);
        let line = e.line("evt_x", "t".into(), "cursor");
        let json = serde_json::to_string(&line).unwrap();
        assert!(
            json.ends_with(
                "\"client_id\":\"cli_0123456789abcdef\",\"client_name\":\"claude-code\",\
                 \"client_counter\":1,\"client_check\":\"ok\",\"harness_mismatch\":true}"
            ),
            "{json}"
        );
        assert_eq!(read_back(&json).client.unwrap().1, 1);
        e.client = checked(ClientCheck::Invalid);
        let line = e.line("evt_x", "t".into(), "cursor");
        assert_eq!(
            line.harness_mismatch, None,
            "only a checked client is compared"
        );
    }

    fn read_back(json: &str) -> LabelEntry {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LABELS_FILE_NAME);
        fs::write(&path, format!("{json}\n")).unwrap();
        verify_labels_in(&path).unwrap().entries.remove(0)
    }

    #[test]
    fn content_origin_is_kept_and_never_ranked() {
        let base = AppendEvidence::in_process();
        for origin in [
            "user",
            "model",
            "tool_output",
            "web",
            "file",
            "unknown",
            "x",
        ] {
            let e = base.clone().with_caller(None, Some(origin));
            assert_eq!(e.label(), Label::LocalUnverified, "origin {origin:?}");
        }
        let e = base.with_caller(None, Some("web"));
        assert_eq!(e.content_origin, Some(ContentOrigin::Web));
        let e = AppendEvidence::in_process().with_caller(None, Some("satellite"));
        assert_eq!(e.content_origin, Some(ContentOrigin::Unknown));
    }

    #[test]
    fn the_line_has_a_stable_shape() {
        let mut e = AppendEvidence::on(Channel::UnixSocket, ProjectTokenEvidence::Ok)
            .with_caller(Some("legacy"), Some("model"));
        e.peer_pid = Some(4242);
        let line = e.line(
            "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "2026-12-04T18:00:00Z".into(),
            "claude-code",
        );
        assert_eq!(
            serde_json::to_string(&line).unwrap(),
            "{\"schema_version\":\"label/1.0\",\"event_id\":\"evt_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\
             \"at\":\"2026-12-04T18:00:00Z\",\"label\":\"legacy\",\"rank\":10,\
             \"channel\":\"unix_socket\",\"project_token\":\"ok\",\
             \"claimed_harness\":\"claude-code\",\"content_origin\":\"model\",\
             \"trust_cap\":\"legacy\",\"peer_pid\":4242}"
        );
        let bare = AppendEvidence::in_process().line("evt_x", "t".into(), "h");
        assert_eq!(
            serde_json::to_string(&bare).unwrap(),
            "{\"schema_version\":\"label/1.0\",\"event_id\":\"evt_x\",\"at\":\"t\",\
             \"label\":\"local_unverified\",\"rank\":20,\"channel\":\"in_process\",\
             \"project_token\":\"not_checked\",\"claimed_harness\":\"h\"}"
        );
    }

    #[test]
    fn claimed_harness_never_raises_a_label() {
        let e = AppendEvidence::in_process();
        for claim in ["daemon", "registered_client", "dreamd"] {
            let line = e.line("evt_x", "t".into(), claim);
            assert_eq!(line.label, "local_unverified");
            assert_eq!(line.claimed_harness, claim);
        }
    }

    #[test]
    fn verify_labels_flags_bad_lines_and_reads_newer_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LABELS_FILE_NAME);
        assert_eq!(verify_labels_in(&path).unwrap(), LabelsReport::default());
        let good = serde_json::to_string(&AppendEvidence::in_process().line(
            "evt_a",
            "2026-12-05T00:00:00Z".into(),
            "claude-code",
        ))
        .unwrap();
        let wrong_rank = good.replace("\"rank\":20", "\"rank\":40");
        let newer = good
            .replace("label/1.0", "label/1.1")
            .replace("\"local_unverified\"", "\"team_reviewed\"")
            .replace("\"rank\":20", "\"rank\":35")
            .replace("in_process", "satellite");
        let body = format!(
            "{good}\nnot json\n{wrong_rank}\n\n{newer}\n{{\"schema_version\":\"label/2.0\"}}\n{good}"
        );
        fs::write(&path, body).unwrap();
        let report = verify_labels_in(&path).unwrap();
        assert_eq!(report.corrupt_lines, vec![2, 3, 6]);
        assert_eq!(report.entries.len(), 2, "the torn tail is not read");
        assert_eq!(report.entries[0].label, Label::LocalUnverified);
        assert_eq!(report.entries[0].channel, "in_process");
        // An unknown label reads at or below its rank, never above.
        assert_eq!(report.entries[1].line, 5);
        assert_eq!(report.entries[1].label, Label::RegisteredClient);
        assert_eq!(report.entries[1].channel, "satellite");
    }

    #[test]
    fn a_failed_append_reopens_on_the_next() {
        let dir = tempfile::tempdir().unwrap();
        // The parent is a file: the open fails.
        let blocker = dir.path().join("provenance");
        fs::write(&blocker, b"").unwrap();
        let mut log = LabelLog::new(blocker.join(LABELS_FILE_NAME));
        let line = AppendEvidence::in_process().line("evt_a", "t".into(), "h");
        assert!(log.append(&line).is_err());
        fs::remove_file(&blocker).unwrap();
        log.append(&line).unwrap();
        let lines = read_label_lines(log.path()).unwrap();
        assert_eq!(lines, vec![line]);
    }
}

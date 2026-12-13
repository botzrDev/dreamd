//! Registered clients and per-request HMAC (DMD-253).
//!
//! The project token (DMD-131) is shared by every harness in a project, so it
//! cannot tell one agent from another. A registered client can: `dreamd
//! client register --name <harness>` makes a 32-byte key for it, and the MCP
//! process that serves that harness signs each append with it. The process
//! that writes the event (the daemon, or an in-process `dreamd mcp`) checks
//! the signature. A valid, fresh one records the event as
//! `registered_client`. A missing, invalid, replayed or revoked one records
//! it as `local_unverified`, as before. No append is ever refused for it.
//!
//! Files, all under `<project>/.agent/.dreamd/clients/` (gitignored with the
//! rest of `.dreamd/`, never committed):
//!
//! - `<client_id>.key`: one JSON object (`client-key/1.0`) with the id, the
//!   registered name and the key as 64 hex digits. `0600` on Unix. Revoking
//!   a client deletes it.
//! - `clients.jsonl`: one append-only line per register and revoke
//!   (`client-log/1.0`). It never holds a key.
//!
//! The MAC is HMAC-SHA256 under the client's key over
//! `dreamd-client-mac/1\n<client_id>\n<counter>\n<body_sha256>`, where the
//! counter strictly increases per client and `body_sha256` is the SHA-256 of
//! the append's [`LearnRequest`](crate::ingress::LearnRequest) body without
//! its `client_auth` ([`body_sha256`]). The checker keeps each client's
//! highest accepted counter (read back from `labels.jsonl` when a store
//! opens), so a replayed request reads `replayed`.
//!
//! What a valid MAC shows: the append came from a process that could read
//! that client's key file. A same-user process can read it too. A label says
//! which channel a memory came through, never that it is true.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::layout::AgentRoot;

/// The `schema_version` of a key file.
pub const CLIENT_KEY_SCHEMA: &str = "client-key/1.0";

/// The `schema_version` of a line of [`CLIENT_LOG_FILE_NAME`].
pub const CLIENT_LOG_SCHEMA: &str = "client-log/1.0";

/// The register and revoke log's name under `clients/`.
pub const CLIENT_LOG_FILE_NAME: &str = "clients.jsonl";

/// The first line of every MAC input, so a MAC made for anything else never
/// checks here.
pub const MAC_DOMAIN: &str = "dreamd-client-mac/1";

/// The environment variable `dreamd mcp` reads for the client to sign as,
/// when `--client` is not given.
pub const CLIENT_ENV: &str = "DREAMD_CLIENT";

/// The longest client name, in bytes.
pub const MAX_NAME_BYTES: usize = 64;

/// The client fields an append carries (`client_auth` in the learn body).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientAuth {
    /// The registered client's id, `cli_` and 16 hex digits.
    pub client_id: String,
    /// Strictly increasing per client.
    pub counter: u64,
    /// HMAC-SHA256, 64 lowercase hex digits.
    pub mac: String,
}

/// What a receiver hands the coordinator: the caller's [`ClientAuth`] and the
/// hash of the body it came with, computed by the receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientClaim {
    pub auth: ClientAuth,
    pub body_sha256: String,
}

/// How a client's MAC checked. Recorded on the label line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientCheck {
    /// Valid and fresh: the event reads `registered_client`.
    Ok,
    /// The MAC does not match the body under that client's key.
    Invalid,
    /// The counter is not above the client's highest accepted one.
    Replayed,
    /// The client was revoked.
    Revoked,
    /// No key file for that id, and no record of it.
    UnknownClient,
}

impl ClientCheck {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ClientCheck::Ok => "ok",
            ClientCheck::Invalid => "invalid",
            ClientCheck::Replayed => "replayed",
            ClientCheck::Revoked => "revoked",
            ClientCheck::UnknownClient => "unknown_client",
        }
    }
}

/// The checked client evidence for one append.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientEvidence {
    /// The id the caller sent. Kept even when it did not check.
    pub client_id: String,
    /// The registered name, when the key file was read.
    pub name: Option<String>,
    pub counter: u64,
    pub check: ClientCheck,
}

/// A registered client's key. `Debug` never prints the key.
#[derive(Clone)]
pub struct ClientKey {
    pub client_id: String,
    pub name: String,
    pub created_at: String,
    key: [u8; 32],
}

impl std::fmt::Debug for ClientKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientKey")
            .field("client_id", &self.client_id)
            .field("name", &self.name)
            .field("key", &"<redacted>")
            .finish()
    }
}

impl ClientKey {
    /// The MAC for an append with `counter` and `body_sha256`.
    #[must_use]
    pub fn mac(&self, counter: u64, body_sha256: &str) -> String {
        hex(&hmac_sha256(
            &self.key,
            mac_input(&self.client_id, counter, body_sha256).as_bytes(),
        ))
    }
}

fn mac_input(client_id: &str, counter: u64, body_sha256: &str) -> String {
    format!("{MAC_DOMAIN}\n{client_id}\n{counter}\n{body_sha256}")
}

#[derive(Serialize, Deserialize)]
struct KeyFile {
    schema_version: String,
    client_id: String,
    name: String,
    key: String,
    created_at: String,
}

/// What a register or revoke wrote to [`CLIENT_LOG_FILE_NAME`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientAction {
    Register,
    Revoke,
}

/// One line of [`CLIENT_LOG_FILE_NAME`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientLogLine {
    pub schema_version: String,
    pub at: String,
    pub action: ClientAction,
    pub client_id: String,
    pub name: String,
}

/// A client as [`list`] shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    pub client_id: String,
    pub name: String,
    pub registered_at: Option<String>,
    pub revoked_at: Option<String>,
    /// The key file is there.
    pub has_key: bool,
}

impl ClientInfo {
    /// Registered, not revoked, and its key is there.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.revoked_at.is_none() && self.has_key
    }
}

/// Errors from registering, revoking or reading clients.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("clients io: {0}")]
    Io(#[from] io::Error),
    #[error("clients encode: {0}")]
    Encode(#[from] serde_json::Error),
    #[error("no .agent/ store at {0}")]
    NoStore(PathBuf),
    #[error(
        "client name {0:?} is not valid: use 1 to {MAX_NAME_BYTES} letters, digits, '.', '_' or '-'"
    )]
    BadName(String),
    #[error("a client named {name:?} is already registered as {client_id}; revoke it first")]
    NameTaken { name: String, client_id: String },
    #[error("no registered client named or with id {0:?}")]
    NotFound(String),
}

/// Whether `name` can be a client name.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether `id` has the shape of a client id: `cli_` and 16 lowercase hex
/// digits. A caller's id is checked before it names a file.
#[must_use]
pub fn valid_id(id: &str) -> bool {
    id.strip_prefix("cli_").is_some_and(|rest| {
        rest.len() == 16 && rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn key_path(root: &AgentRoot, client_id: &str) -> PathBuf {
    root.clients_dir().join(format!("{client_id}.key"))
}

fn log_path(root: &AgentRoot) -> PathBuf {
    root.clients_dir().join(CLIENT_LOG_FILE_NAME)
}

/// Every line of the register and revoke log, in order. A line that does not
/// parse is skipped; a missing file has none.
pub fn read_log(root: &AgentRoot) -> Result<Vec<ClientLogLine>, ClientError> {
    let bytes = crate::provenance::read_or_empty(&log_path(root))?;
    Ok(bytes
        .split(|b| *b == b'\n')
        .filter_map(|raw| serde_json::from_slice::<ClientLogLine>(raw).ok())
        .collect())
}

fn append_log(root: &AgentRoot, line: &ClientLogLine) -> Result<(), ClientError> {
    let mut out = serde_json::to_vec(line)?;
    out.push(b'\n');
    let path = log_path(root);
    let mut file = OpenOptions::new().append(true).create(true).open(path)?;
    file.write_all(&out)?;
    file.sync_data()?;
    Ok(())
}

/// Read the key file for `client_id`, or `Ok(None)` when there is none or it
/// does not hold a key for that id.
pub fn read_key(root: &AgentRoot, client_id: &str) -> Result<Option<ClientKey>, ClientError> {
    if !valid_id(client_id) {
        return Ok(None);
    }
    let raw = match fs::read(key_path(root, client_id)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let Ok(file) = serde_json::from_slice::<KeyFile>(&raw) else {
        return Ok(None);
    };
    let Some(key) = crate::daemon_client::decode_hex32(file.key.trim()) else {
        return Ok(None);
    };
    if file.client_id != client_id || !file.schema_version.starts_with("client-key/1.") {
        return Ok(None);
    }
    Ok(Some(ClientKey {
        client_id: file.client_id,
        name: file.name,
        created_at: file.created_at,
        key,
    }))
}

/// Every client the log or the key files name, by id.
pub fn list(root: &AgentRoot) -> Result<Vec<ClientInfo>, ClientError> {
    let mut by_id: BTreeMap<String, ClientInfo> = BTreeMap::new();
    for line in read_log(root)? {
        let info = by_id
            .entry(line.client_id.clone())
            .or_insert_with(|| ClientInfo {
                client_id: line.client_id.clone(),
                name: line.name.clone(),
                registered_at: None,
                revoked_at: None,
                has_key: false,
            });
        match line.action {
            ClientAction::Register => info.registered_at = Some(line.at),
            ClientAction::Revoke => info.revoked_at = Some(line.at),
        }
    }
    let dir = root.clients_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(by_id.into_values().collect());
        }
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".key") else {
            continue;
        };
        if let Some(key) = read_key(root, id)? {
            let info = by_id
                .entry(key.client_id.clone())
                .or_insert_with(|| ClientInfo {
                    client_id: key.client_id.clone(),
                    name: key.name.clone(),
                    registered_at: Some(key.created_at.clone()),
                    revoked_at: None,
                    has_key: false,
                });
            info.has_key = true;
        }
    }
    Ok(by_id.into_values().collect())
}

/// The active client whose id or name is `selector`.
pub fn find_active(root: &AgentRoot, selector: &str) -> Result<Option<ClientKey>, ClientError> {
    let selector = selector.trim();
    for info in list(root)? {
        if info.is_active() && (info.client_id == selector || info.name == selector) {
            return read_key(root, &info.client_id);
        }
    }
    Ok(None)
}

/// `dreamd client register --name <name>`: make a client and its key.
///
/// Refuses a name an active client already has. Writes the key file new
/// (`0600` on Unix), then the log line. Never prints or logs the key.
pub fn register(root: &AgentRoot, name: &str, now_sec: i64) -> Result<ClientKey, ClientError> {
    let name = name.trim();
    if !valid_name(name) {
        return Err(ClientError::BadName(name.to_owned()));
    }
    if !root.agent_dir().is_dir() {
        return Err(ClientError::NoStore(root.agent_dir()));
    }
    if let Some(taken) = list(root)?
        .into_iter()
        .find(|c| c.is_active() && c.name == name)
    {
        return Err(ClientError::NameTaken {
            name: name.to_owned(),
            client_id: taken.client_id,
        });
    }
    let dir = root.clients_dir();
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }

    let mut id_bytes = [0u8; 8];
    let mut key = [0u8; 32];
    getrandom::getrandom(&mut id_bytes)
        .and_then(|()| getrandom::getrandom(&mut key))
        .map_err(|e| io::Error::other(format!("could not read random bytes: {e}")))?;
    let client_id = format!("cli_{}", hex(&id_bytes));
    let at = crate::labels::rfc3339(now_sec);
    let file = KeyFile {
        schema_version: CLIENT_KEY_SCHEMA.to_owned(),
        client_id: client_id.clone(),
        name: name.to_owned(),
        key: hex(&key),
        created_at: at.clone(),
    };
    let mut body = serde_json::to_vec(&file)?;
    body.push(b'\n');
    let path = key_path(root, &client_id);
    let tmp = dir.join(format!("{client_id}.{}.tmp", std::process::id()));
    crate::project_token::write_private(&tmp, &body)?;
    let renamed = fs::rename(&tmp, &path);
    if renamed.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    renamed?;

    append_log(
        root,
        &ClientLogLine {
            schema_version: CLIENT_LOG_SCHEMA.to_owned(),
            at: at.clone(),
            action: ClientAction::Register,
            client_id: client_id.clone(),
            name: name.to_owned(),
        },
    )?;
    tracing::info!(client_id = %client_id, name = %name, "registered a client");
    Ok(ClientKey {
        client_id,
        name: name.to_owned(),
        created_at: at,
        key,
    })
}

/// `dreamd client revoke <id|name>`: log the revoke, then delete the key, so
/// nothing can sign as that client again. Appends it signed after this read
/// `revoked`.
pub fn revoke(root: &AgentRoot, selector: &str, now_sec: i64) -> Result<ClientInfo, ClientError> {
    let selector = selector.trim();
    let Some(mut info) = list(root)?
        .into_iter()
        .find(|c| c.revoked_at.is_none() && (c.client_id == selector || c.name == selector))
    else {
        return Err(ClientError::NotFound(selector.to_owned()));
    };
    let at = crate::labels::rfc3339(now_sec);
    fs::create_dir_all(root.clients_dir())?;
    append_log(
        root,
        &ClientLogLine {
            schema_version: CLIENT_LOG_SCHEMA.to_owned(),
            at: at.clone(),
            action: ClientAction::Revoke,
            client_id: info.client_id.clone(),
            name: info.name.clone(),
        },
    )?;
    match fs::remove_file(key_path(root, &info.client_id)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    tracing::info!(client_id = %info.client_id, name = %info.name, "revoked a client");
    info.revoked_at = Some(at);
    info.has_key = false;
    Ok(info)
}

/// The writer's check of client MACs. One per locked coordinator; it keeps
/// each client's highest accepted counter.
#[derive(Debug)]
pub struct ClientVerifier {
    root: AgentRoot,
    last: HashMap<String, u64>,
}

impl ClientVerifier {
    /// A checker for `root`, with the highest counter each client had
    /// accepted in `labels.jsonl`.
    #[must_use]
    pub fn load(root: &AgentRoot) -> Self {
        let mut last: HashMap<String, u64> = HashMap::new();
        for line in crate::labels::read_label_lines(&root.provenance_labels()).unwrap_or_default() {
            if let (Some(id), Some(counter), Some(ClientCheck::Ok)) =
                (line.client_id, line.client_counter, line.client_check)
            {
                let slot = last.entry(id).or_default();
                *slot = (*slot).max(counter);
            }
        }
        Self {
            root: root.clone(),
            last,
        }
    }

    /// Check `claim`. Only `Ok` moves the client's counter. Never fails: a
    /// key file that cannot be read checks as `unknown_client`.
    pub fn verify(&mut self, claim: &ClientClaim) -> ClientEvidence {
        let id = claim.auth.client_id.clone();
        let mut evidence = ClientEvidence {
            client_id: id.clone(),
            name: None,
            counter: claim.auth.counter,
            check: ClientCheck::UnknownClient,
        };
        let key = match read_key(&self.root, &id) {
            Ok(Some(key)) => key,
            Ok(None) | Err(_) => {
                if self.revoked().contains(&id) {
                    evidence.check = ClientCheck::Revoked;
                }
                return evidence;
            }
        };
        evidence.name = Some(key.name.clone());
        if self.revoked().contains(&id) {
            evidence.check = ClientCheck::Revoked;
            return evidence;
        }
        let want = key.mac(claim.auth.counter, &claim.body_sha256);
        if !constant_time_eq_hex(&want, &claim.auth.mac) {
            evidence.check = ClientCheck::Invalid;
            return evidence;
        }
        if self
            .last
            .get(&id)
            .is_some_and(|last| claim.auth.counter <= *last)
        {
            evidence.check = ClientCheck::Replayed;
            return evidence;
        }
        self.last.insert(id, claim.auth.counter);
        evidence.check = ClientCheck::Ok;
        evidence
    }

    fn revoked(&self) -> HashSet<String> {
        read_log(&self.root)
            .unwrap_or_default()
            .into_iter()
            .filter(|l| l.action == ClientAction::Revoke)
            .map(|l| l.client_id)
            .collect()
    }
}

/// Whether two hex MACs are equal, in time that depends only on their
/// lengths. Case is not a secret.
fn constant_time_eq_hex(want: &str, got: &str) -> bool {
    let got = got.trim().to_ascii_lowercase();
    if want.len() != got.len() {
        return false;
    }
    want.bytes()
        .zip(got.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

/// The MCP process's signer: signs each append as one registered client.
///
/// The key is read on the first append that finds it, so a client registered
/// after `dreamd mcp` started is picked up. The counter is the larger of the
/// last one plus one and the wall clock in microseconds, so it keeps rising
/// across restarts with no state file.
#[derive(Debug)]
pub struct ClientSigner {
    root: AgentRoot,
    selector: String,
    state: Mutex<SignerState>,
    /// Held from [`Self::sign`] until the append is written (see
    /// [`Self::in_order`]), so the writer sees this client's counters in the
    /// order they were signed.
    order: tokio::sync::Mutex<()>,
}

#[derive(Debug, Default)]
struct SignerState {
    key: Option<ClientKey>,
    last_counter: u64,
    warned: bool,
}

impl ClientSigner {
    /// A signer for the client named (or with id) `selector` in `root`.
    #[must_use]
    pub fn new(root: AgentRoot, selector: impl Into<String>) -> Self {
        Self {
            root,
            selector: selector.into(),
            state: Mutex::new(SignerState::default()),
            order: tokio::sync::Mutex::new(()),
        }
    }

    /// Wait for this client's earlier signed appends to be written, and hold
    /// the next turn until the guard drops. The writer refuses a counter at
    /// or below the last one it saw (`replayed`), so two appends signed in
    /// one order and written in the other would label the first
    /// `local_unverified`. A harness that sends tool calls in parallel did
    /// exactly that. Hold the guard across [`Self::sign`] and the append.
    pub async fn in_order(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.order.lock().await
    }

    /// The client this signer was asked to sign as.
    #[must_use]
    pub fn selector(&self) -> &str {
        &self.selector
    }

    /// Sign an append whose body hashes to `body_sha256`. `None` when no
    /// active client matches: the append goes unsigned and reads
    /// `local_unverified`, as before.
    pub fn sign(&self, body_sha256: &str) -> Option<ClientAuth> {
        let mut state = self.state.lock().ok()?;
        if state.key.is_none() {
            match find_active(&self.root, &self.selector) {
                Ok(Some(key)) => state.key = Some(key),
                Ok(None) | Err(_) => {
                    if !state.warned {
                        state.warned = true;
                        eprintln!(
                            "dreamd mcp: no registered client {:?} in this project; appends are \
                             not signed. Run `dreamd client register --name {}`.",
                            self.selector, self.selector
                        );
                    }
                    return None;
                }
            }
        }
        let now_micros = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_micros())
                .unwrap_or(0),
        )
        .unwrap_or(u64::MAX);
        let counter = now_micros.max(state.last_counter.saturating_add(1));
        state.last_counter = counter;
        let key = state.key.as_ref()?;
        Some(ClientAuth {
            client_id: key.client_id.clone(),
            counter,
            mac: key.mac(counter, body_sha256),
        })
    }
}

/// SHA-256 of `bytes`, lowercase hex.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// The body hash a client MAC covers: SHA-256 of the serialized
/// [`LearnRequest`](crate::ingress::LearnRequest) with `client_auth` taken
/// out. The client and the writer serialize the same struct, so they agree.
#[must_use]
pub fn body_sha256(req: &crate::ingress::LearnRequest) -> String {
    let mut bare = req.clone();
    bare.client_auth = None;
    sha256_hex(&serde_json::to_vec(&bare).unwrap_or_default())
}

/// HMAC-SHA256 (RFC 2104) over `sha2`.
#[must_use]
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= block[i];
        opad[i] ^= block[i];
    }
    let inner = Sha256::new()
        .chain_update(ipad)
        .chain_update(msg)
        .finalize();
    Sha256::new()
        .chain_update(opad)
        .chain_update(inner)
        .finalize()
        .into()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// The key file path for `client_id`, for messages.
#[must_use]
pub fn key_file(root: &AgentRoot, client_id: &str) -> PathBuf {
    key_path(root, client_id)
}

#[cfg(test)]
mod tests;

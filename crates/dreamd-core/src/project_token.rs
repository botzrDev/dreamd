//! Per-project tokens (DMD-131): a caller reaches a project's memory through
//! the daemon only if it can read that project's token.
//!
//! The token is 32 random bytes from the OS CSPRNG, stored as 64 lowercase hex
//! digits and a newline at `<project>/.agent/.dreamd/project_token`
//! ([`AgentRoot::project_token`]). `.agent/.dreamd/` is gitignored by
//! `dreamd init`, so the token never travels with the repo. On Unix the file
//! is `0600`.
//!
//! Every request that names a project with `X-Agent-Root` must carry the same
//! value in [`PROJECT_TOKEN_HEADER`]. The daemon reads the file on every
//! request, as it reads `auth.json`, so there is nothing to invalidate.
//!
//! The file is the only record. Nothing about the token is in the registry or
//! in a harness config: a client finds its project, then reads the token from
//! that project's store. A caller that can read only its own project, such as
//! an agent in a filesystem sandbox, can therefore reach only its own memory
//! through the daemon.
//!
//! [`load_or_mint`] is the one way to make a token. `dreamd init` mints it for
//! a new store, and the daemon mints it on the first request for a store that
//! has none, and refuses that request. Clients only read it ([`attach`]); a
//! client that was refused because the daemon just minted the token reads it
//! and sends once more ([`should_retry`]). Minting is safe against a race: the
//! token is written to a private temporary file and hard-linked into place, so
//! a reader never sees a half-written token and two minters agree on one.

use std::io;
use std::path::{Path, PathBuf};

use crate::daemon_client::decode_hex32;
use crate::layout::AgentRoot;

/// The request header that carries the project token.
pub const PROJECT_TOKEN_HEADER: &str = "x-dreamd-project-token";

/// The start of every message the daemon sends with a refused project token
/// (`403`). Clients match on it to explain the refusal.
pub const PROJECT_TOKEN_REFUSED_PREFIX: &str = "X-Dreamd-Project-Token";

/// A project's token. The bytes are private, and `Debug` never prints them, so
/// the token cannot reach a log line by accident.
pub struct ProjectToken([u8; 32]);

impl std::fmt::Debug for ProjectToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProjectToken(<redacted>)")
    }
}

impl ProjectToken {
    /// The 64-lowercase-hex form: the file's contents and the header's value.
    pub fn as_hex(&self) -> String {
        hex32(&self.0)
    }

    /// Whether `presented` is this token. Constant time over the 32 bytes once
    /// `presented` decodes, as `AuthToken::matches_hex` is: a wrong length or
    /// alphabet is public information about the request, not the secret.
    pub fn matches_hex(&self, presented: &str) -> bool {
        let Some(presented) = decode_hex32(presented.trim()) else {
            return false;
        };
        self.0
            .iter()
            .zip(presented.iter())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
    }
}

fn hex32(bytes: &[u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// The token file's path for the project at `project_root`.
pub fn token_path(project_root: &Path) -> PathBuf {
    AgentRoot::new(project_root).project_token()
}

/// Read the project's token, or `Ok(None)` when there is no file or the file
/// does not hold one. Never mints.
pub fn read(project_root: &Path) -> io::Result<Option<ProjectToken>> {
    match std::fs::read_to_string(token_path(project_root)) {
        Ok(raw) => Ok(decode_hex32(raw.trim()).map(ProjectToken)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The project's token, minted first if the store has none.
///
/// Mints only into an existing store: if `<project>/.agent/` is absent this is
/// `NotFound` and nothing is created. `.agent/.dreamd/` is created when it is
/// missing (after `git clean -fdX`, say). A file that does not hold a token is
/// replaced with a new one.
pub fn load_or_mint(project_root: &Path) -> io::Result<ProjectToken> {
    if let Some(token) = read(project_root)? {
        return Ok(token);
    }
    let root = AgentRoot::new(project_root);
    if !root.agent_dir().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no project store at {}", root.agent_dir().display()),
        ));
    }
    std::fs::create_dir_all(root.dreamd_dir())?;

    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|e| io::Error::other(format!("could not read 32 random bytes: {e}")))?;
    let fresh = ProjectToken(bytes);

    let path = root.project_token();
    let tmp = root.dreamd_dir().join(format!(
        "project_token.{}.{}.tmp",
        std::process::id(),
        hex32(&bytes).get(..8).unwrap_or("0")
    ));
    write_private(&tmp, format!("{}\n", fresh.as_hex()).as_bytes())?;

    // Publish with a hard link: it fails if the name exists, so the first
    // minter wins and a reader never sees a partial file.
    let linked = std::fs::hard_link(&tmp, &path);
    let result = match linked {
        Ok(()) => Ok(fresh),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => match read(project_root)? {
            Some(winner) => Ok(winner),
            // The file there holds no token: replace it.
            None => std::fs::rename(&tmp, &path).map(|()| fresh),
        },
        // A file system without hard links: replace by rename.
        Err(_) => std::fs::rename(&tmp, &path).map(|()| fresh),
    };
    let _ = std::fs::remove_file(&tmp);
    result
}

/// Create `path` new and write `contents`, `0600` on Unix.
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

/// Put the project's token on `req` as [`PROJECT_TOKEN_HEADER`] when the store
/// has one, and return the value sent. Never mints: a client writes nothing
/// into a store, so a store with no token (or no store at all) goes without
/// one, and the daemon's answer decides. Every client request that carries
/// `X-Agent-Root` goes through this.
pub fn attach<B>(req: &mut hyper::Request<B>, project_root: &Path) -> io::Result<Option<String>> {
    let Some(token) = read(project_root)? else {
        req.headers_mut().remove(PROJECT_TOKEN_HEADER);
        return Ok(None);
    };
    let hex = token.as_hex();
    let value = hyper::header::HeaderValue::from_str(&hex)
        .map_err(|e| io::Error::other(format!("project token header: {e}")))?;
    req.headers_mut().insert(PROJECT_TOKEN_HEADER, value);
    Ok(Some(hex))
}

/// Whether a client should send its request once more after a `403` whose
/// body is `body`: the daemon refused the project token, and the store now
/// holds a token other than the one `sent`. That is the case when the daemon
/// minted the token on the refused request (a store with none, or one whose
/// `.agent/.dreamd/` was removed). A `403` runs no handler, so resending an
/// append cannot store it twice.
pub fn should_retry(body: &[u8], project_root: &Path, sent: Option<&str>) -> bool {
    let refused = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error")?.as_str().map(str::to_owned))
        .is_some_and(|msg| msg.starts_with(PROJECT_TOKEN_REFUSED_PREFIX));
    if !refused {
        return false;
    }
    match read(project_root) {
        Ok(Some(now)) => sent.is_none_or(|sent| !now.matches_hex(sent)),
        _ => false,
    }
}

/// The message a `403` carries when a request's project token is missing or
/// wrong. It names the file to read, never the token.
pub fn refused_message(project_root: &Path) -> String {
    format!(
        "{PROJECT_TOKEN_REFUSED_PREFIX} missing or wrong: send the token stored in {} \
         (DMD-131). A caller reaches a project's memory only with that project's token.",
        token_path(project_root).display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent")).unwrap();
        dir
    }

    #[test]
    fn mints_once_and_reads_back_the_same_token() {
        let dir = store();
        let first = load_or_mint(dir.path()).unwrap();
        let second = load_or_mint(dir.path()).unwrap();
        assert_eq!(first.as_hex(), second.as_hex());
        assert!(first.matches_hex(&second.as_hex()));
        let raw = std::fs::read_to_string(token_path(dir.path())).unwrap();
        assert_eq!(raw, format!("{}\n", first.as_hex()));
        assert_eq!(first.as_hex().len(), 64);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path().join(".agent/.dreamd"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn attach_sets_the_header_to_the_stored_token() {
        let dir = store();
        load_or_mint(dir.path()).unwrap();
        let mut req = hyper::Request::new(());
        let returned = attach(&mut req, dir.path()).unwrap().unwrap();
        let sent = req.headers()[PROJECT_TOKEN_HEADER].to_str().unwrap();
        assert_eq!(sent, returned);
        assert!(read(dir.path()).unwrap().unwrap().matches_hex(sent));
    }

    #[test]
    fn attach_never_mints() {
        let dir = store();
        let mut req = hyper::Request::new(());
        assert_eq!(attach(&mut req, dir.path()).unwrap(), None);
        assert!(req.headers().get(PROJECT_TOKEN_HEADER).is_none());
        assert!(!dir.path().join(".agent/.dreamd").exists());
    }

    #[test]
    fn should_retry_only_on_a_token_refusal_with_a_new_token() {
        let dir = store();
        let refusal = serde_json::to_vec(&serde_json::json!({
            "error": refused_message(dir.path())
        }))
        .unwrap();
        // No token in the store yet: nothing new to send.
        assert!(!should_retry(&refusal, dir.path(), None));
        let token = load_or_mint(dir.path()).unwrap().as_hex();
        assert!(should_retry(&refusal, dir.path(), None));
        assert!(should_retry(&refusal, dir.path(), Some(&"0".repeat(64))));
        assert!(!should_retry(&refusal, dir.path(), Some(&token)));
        let other = br#"{"error":"forbidden: peer UID does not match daemon owner"}"#;
        assert!(!should_retry(other, dir.path(), None));
    }

    #[test]
    fn two_projects_get_different_tokens() {
        let (a, b) = (store(), store());
        let ta = load_or_mint(a.path()).unwrap();
        let tb = load_or_mint(b.path()).unwrap();
        assert!(!ta.matches_hex(&tb.as_hex()));
    }

    #[test]
    fn no_store_mints_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let err = load_or_mint(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(!dir.path().join(".agent").exists());
    }

    #[test]
    fn a_file_without_a_token_is_replaced() {
        let dir = store();
        std::fs::create_dir_all(dir.path().join(".agent/.dreamd")).unwrap();
        std::fs::write(token_path(dir.path()), "not a token\n").unwrap();
        let token = load_or_mint(dir.path()).unwrap();
        assert_eq!(read(dir.path()).unwrap().unwrap().as_hex(), token.as_hex());
    }

    #[test]
    fn concurrent_minters_agree() {
        let dir = store();
        let root = dir.path().to_path_buf();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let root = root.clone();
                std::thread::spawn(move || load_or_mint(&root).unwrap().as_hex())
            })
            .collect();
        let tokens: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(tokens.iter().all(|t| t == &tokens[0]), "{tokens:?}");
        assert_eq!(read(&root).unwrap().unwrap().as_hex(), tokens[0]);
    }

    #[test]
    fn matches_hex_refuses_wrong_shapes() {
        let dir = store();
        let token = load_or_mint(dir.path()).unwrap();
        assert!(!token.matches_hex(""));
        assert!(!token.matches_hex(&token.as_hex()[..63]));
        assert!(!token.matches_hex(&"0".repeat(64)));
        assert!(token.matches_hex(&token.as_hex().to_uppercase()));
    }

    #[test]
    fn debug_never_prints_the_token() {
        let dir = store();
        let token = load_or_mint(dir.path()).unwrap();
        let shown = format!("{token:?}");
        assert!(!shown.contains(&token.as_hex()));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = store();
        load_or_mint(dir.path()).unwrap();
        let mode = std::fs::metadata(token_path(dir.path()))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

//! `dreamd client register|revoke|list` (DMD-253): registered clients.
//!
//! A registered client has its own 32-byte key in
//! `.agent/.dreamd/clients/`. The MCP server started with `--client <NAME>`
//! (or `DREAMD_CLIENT`) signs each append with it, and the writer labels a
//! valid, fresh signature `registered_client`. These commands never print a
//! key. They take no writer lock: they touch only `clients/`, and the writer
//! reads a key file on each signed append.

use std::io::Write;
use std::path::Path;

use dreamd_core::clients::{self, ClientError};
use dreamd_core::{AgentRoot, LayoutError};

/// Why a `dreamd client` command failed.
#[derive(Debug)]
pub enum ClientCliError {
    /// No `.agent/` store found walking up from `cwd`. Exit 2.
    NotFound,
    /// A bad name, a taken name, or no such client. Exit 2.
    Usage(ClientError),
    /// Reading or writing `clients/` failed. Exit 1.
    Clients(ClientError),
    /// Output failure. Exit 1.
    Io(std::io::Error),
}

impl ClientCliError {
    /// The process exit code for this error.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::NotFound | Self::Usage(_) => 2,
            Self::Clients(_) | Self::Io(_) => 1,
        }
    }
}

impl From<std::io::Error> for ClientCliError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<ClientError> for ClientCliError {
    fn from(e: ClientError) -> Self {
        match e {
            ClientError::BadName(_) | ClientError::NameTaken { .. } | ClientError::NotFound(_) => {
                Self::Usage(e)
            }
            ClientError::NoStore(_) => Self::NotFound,
            other => Self::Clients(other),
        }
    }
}

impl std::fmt::Display for ClientCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no .agent/ directory found. Run `dreamd init` first"),
            Self::Usage(e) | Self::Clients(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ClientCliError {}

fn root(cwd: &Path) -> Result<AgentRoot, ClientCliError> {
    match AgentRoot::discover(cwd) {
        Ok(r) => Ok(r),
        Err(LayoutError::NotFound) => Err(ClientCliError::NotFound),
    }
}

/// `dreamd client register --name <name>`.
///
/// stdout: `client_registered: id=<id> name=<name> key=<path>`, then how to
/// sign with it.
pub fn register(
    cwd: &Path,
    name: &str,
    now_sec: i64,
    out: &mut impl Write,
) -> Result<(), ClientCliError> {
    let root = root(cwd)?;
    let key = clients::register(&root, name, now_sec)?;
    writeln!(
        out,
        "client_registered: id={} name={} key={}",
        key.client_id,
        key.name,
        clients::key_file(&root, &key.client_id).display()
    )?;
    writeln!(
        out,
        "To sign this harness's appends, start its MCP server with `--client {}` \
         (or set {}={}). Signed appends are labelled registered_client.",
        key.name,
        clients::CLIENT_ENV,
        key.name
    )?;
    Ok(())
}

/// `dreamd client revoke <id|name>`.
///
/// stdout: `client_revoked: id=<id> name=<name> at=<time>`.
pub fn revoke(
    cwd: &Path,
    selector: &str,
    now_sec: i64,
    out: &mut impl Write,
) -> Result<(), ClientCliError> {
    let root = root(cwd)?;
    let info = clients::revoke(&root, selector, now_sec)?;
    writeln!(
        out,
        "client_revoked: id={} name={} at={}",
        info.client_id,
        info.name,
        info.revoked_at.as_deref().unwrap_or("")
    )?;
    Ok(())
}

/// `dreamd client list`.
///
/// stdout: one `client: id=<id> name=<name> state=<active|revoked|no_key>
/// registered=<time>` line per client, or `clients: none`.
pub fn list(cwd: &Path, out: &mut impl Write) -> Result<(), ClientCliError> {
    let root = root(cwd)?;
    let all = clients::list(&root)?;
    if all.is_empty() {
        writeln!(out, "clients: none")?;
        return Ok(());
    }
    for c in all {
        let state = if c.revoked_at.is_some() {
            "revoked"
        } else if c.has_key {
            "active"
        } else {
            "no_key"
        };
        write!(
            out,
            "client: id={} name={} state={state} registered={}",
            c.client_id,
            c.name,
            c.registered_at.as_deref().unwrap_or("-")
        )?;
        if let Some(at) = &c.revoked_at {
            write!(out, " revoked={at}")?;
        }
        writeln!(out)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent")).unwrap();
        dir
    }

    fn text(buf: Vec<u8>) -> String {
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn register_list_revoke_round_trip() {
        let dir = store();
        let mut out = Vec::new();
        register(dir.path(), "claude-code", 1_765_000_000, &mut out).unwrap();
        let shown = text(out);
        assert!(shown.starts_with("client_registered: id=cli_"), "{shown}");
        assert!(shown.contains("name=claude-code"));
        assert!(shown.contains("--client claude-code"));

        let mut out = Vec::new();
        list(dir.path(), &mut out).unwrap();
        let listed = text(out);
        assert!(listed.contains("name=claude-code state=active"), "{listed}");

        let mut out = Vec::new();
        revoke(dir.path(), "claude-code", 1_765_000_100, &mut out).unwrap();
        assert!(text(out).starts_with("client_revoked: id=cli_"));

        let mut out = Vec::new();
        list(dir.path(), &mut out).unwrap();
        let listed = text(out);
        assert!(listed.contains("state=revoked"), "{listed}");
        assert!(listed.contains("revoked=2025-12-06T05:48:20Z"), "{listed}");
    }

    #[test]
    fn errors_map_to_exit_codes() {
        let dir = store();
        let mut out = Vec::new();
        let bad = register(dir.path(), "has space", 0, &mut out).unwrap_err();
        assert_eq!(bad.exit_code(), 2);
        register(dir.path(), "cursor", 0, &mut out).unwrap();
        let taken = register(dir.path(), "cursor", 0, &mut out).unwrap_err();
        assert_eq!(taken.exit_code(), 2);
        assert!(taken.to_string().contains("revoke it first"));
        let missing = revoke(dir.path(), "nobody", 0, &mut out).unwrap_err();
        assert_eq!(missing.exit_code(), 2);
        let none = tempfile::tempdir().unwrap();
        let err = list(none.path(), &mut out).unwrap_err();
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn an_empty_store_lists_none() {
        let dir = store();
        let mut out = Vec::new();
        list(dir.path(), &mut out).unwrap();
        assert_eq!(text(out), "clients: none\n");
    }
}

//! MCP config merge writer for `dreamd setup` (AILAB-550).
//!
//! Splits into a pure classifier (`classify`) and the disk-touching
//! `plan` / `apply` pair, so the compatible-or-conflict verdict on an
//! existing `dreamd` entry is unit-testable without a filesystem.

use std::path::PathBuf;

use dreamd_core::io::write_atomic;
use serde_json::{Map, Value};

/// Verdict for an existing `mcpServers.dreamd` entry.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// `command == "npx"` and some `args` element is exactly `dreamd-mcp`.
    Compatible,
    /// Anything else. Carries the reason shown on stderr.
    Conflict(String),
}

/// The unscoped npm package `setup` wires, matched exactly (AGENTS.md
/// `npm-dreamd-mcp-unscoped`).
const PACKAGE: &str = "dreamd-mcp";

/// Classify an existing `mcpServers.dreamd` block against the floating pin.
///
/// Compatible iff `command == "npx"` and some `args` element is exactly
/// the string `dreamd-mcp`. Everything else conflicts, and the match is exact:
/// a version-pinned token, a scoped name, or a longer package name all conflict
/// because none of them re-resolve to the package's `latest` dist-tag.
pub(crate) fn classify(block: &Value) -> Verdict {
    let Some(obj) = block.as_object() else {
        return Verdict::Conflict("entry is not a JSON object".into());
    };
    let command = match obj.get("command").and_then(Value::as_str) {
        Some(c) => c,
        None => return Verdict::Conflict("entry has no string \"command\" field".into()),
    };
    if command != "npx" {
        return Verdict::Conflict(format!("command is {command:?}, expected \"npx\""));
    }
    let args = obj.get("args").and_then(Value::as_array);
    let runs_package = args.is_some_and(|args| {
        args.iter()
            .any(|a| a.as_str().is_some_and(|a| a == PACKAGE))
    });
    if !runs_package {
        let found = args.map_or_else(
            || "none".to_string(),
            |args| serde_json::Value::Array(args.clone()).to_string(),
        );
        return Verdict::Conflict(format!(
            "args do not run the floating {PACKAGE} package (found: {found})"
        ));
    }
    Verdict::Compatible
}

/// What [`apply`] would do to one target file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// No file yet — write a fresh document.
    Create,
    /// File exists without a compatible `dreamd` entry to keep — merge ours in.
    Merge,
    /// Already points at the floating `dreamd-mcp` package — leave it alone.
    AlreadyWired,
    /// Occupied by an incompatible entry; only `--force` may replace it.
    Conflict(String),
}

/// One target file plus the document that would be written to it.
#[derive(Debug)]
pub(crate) struct TargetPlan {
    /// Absolute path on disk.
    pub path: PathBuf,
    /// Project-relative label used in every user-facing message.
    pub label: &'static str,
    pub action: Action,
    /// Exact bytes [`apply`] would write. `None` for [`Action::AlreadyWired`].
    pub contents: Option<String>,
}

/// Failure modes of the MCP merge. `dreamd setup` exits 1 on every one.
#[derive(Debug)]
pub enum McpError {
    /// Existing config is not parseable JSON. `--force` cannot override this:
    /// a file `setup` could not read is never overwritten.
    Malformed { label: &'static str, detail: String },
    /// An incompatible `dreamd` entry blocked the write and `--force` was absent.
    Conflict { label: &'static str, reason: String },
    /// Reading the target, creating its parent directory, or writing it failed.
    Io {
        label: &'static str,
        source: std::io::Error,
    },
}

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed { label, detail } => {
                write!(f, "{label} is not valid JSON: {detail}")
            }
            Self::Conflict { label, reason } => {
                write!(f, "{label} has a conflicting \"dreamd\" entry: {reason}")
            }
            Self::Io { label, source } => write!(f, "{label}: {source}"),
        }
    }
}

impl std::error::Error for McpError {}

/// Read + classify the target at `path` without writing anything. `label`
/// names it in every message (`.mcp.json`, `~/.claude.json`).
/// With
/// `keep_bytes`, a merge into an existing file inserts the `dreamd` entry and
/// keeps every other byte of the file as it was ([`insert_entry`]), instead of
/// rewriting it as pretty JSON. A user-level config (`~/.claude.json`) holds a
/// lot of the harness's own state, and setup must not reorder or reformat it
/// (DMD-73). Where the insert does not apply (a `--force` replacement), the
/// file is rewritten as pretty JSON.
pub(crate) fn plan_at(
    path: PathBuf,
    label: &'static str,
    keep_bytes: bool,
) -> Result<TargetPlan, McpError> {
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut servers = Map::new();
            servers.insert("dreamd".into(), floating_block());
            let mut doc = Map::new();
            doc.insert("mcpServers".into(), Value::Object(servers));
            return Ok(TargetPlan {
                path,
                label,
                action: Action::Create,
                contents: Some(render(&Value::Object(doc))),
            });
        }
        Err(source) => return Err(McpError::Io { label, source }),
    };

    // A file that does not parse is never overwritten, not even with `--force`.
    let parsed: Value = serde_json::from_str(&raw).map_err(|e| McpError::Malformed {
        label,
        detail: e.to_string(),
    })?;
    let Value::Object(mut doc) = parsed else {
        return Err(McpError::Malformed {
            label,
            detail: "top-level value is not a JSON object".into(),
        });
    };
    let mut servers = match doc.remove("mcpServers") {
        None => Map::new(),
        Some(Value::Object(servers)) => servers,
        Some(_) => {
            return Err(McpError::Malformed {
                label,
                detail: "\"mcpServers\" is not a JSON object".into(),
            })
        }
    };

    let action = match servers.get("dreamd") {
        None => Action::Merge,
        Some(existing) => match classify(existing) {
            Verdict::Compatible => Action::AlreadyWired,
            Verdict::Conflict(reason) => Action::Conflict(reason),
        },
    };
    if action == Action::AlreadyWired {
        // Byte-preserving no-op: a file that is already wired is not reformatted.
        return Ok(TargetPlan {
            path,
            label,
            action,
            contents: None,
        });
    }

    if keep_bytes && action == Action::Merge {
        if let Some(contents) = insert_entry(&raw) {
            return Ok(TargetPlan {
                path,
                label,
                action,
                contents: Some(contents),
            });
        }
    }
    servers.insert("dreamd".into(), floating_block());
    doc.insert("mcpServers".into(), Value::Object(servers));
    Ok(TargetPlan {
        path,
        label,
        action,
        contents: Some(render(&Value::Object(doc))),
    })
}

/// `raw`, a JSON object with no `mcpServers.dreamd`, with the floating
/// `dreamd` entry inserted and every other byte kept (DMD-73). The entry goes
/// first in an existing top-level `mcpServers` object, or a new
/// `mcpServers` member goes last in the top-level object. `None` when `raw`
/// is not shaped that way, or when the result does not parse back to `raw`
/// plus the entry; the caller then rewrites the file whole.
pub(crate) fn insert_entry(raw: &str) -> Option<String> {
    let entry = FLOATING_ENTRY;
    let bytes = raw.as_bytes();
    let open = skip_ws(bytes, 0);
    if bytes.get(open) != Some(&b'{') {
        return None;
    }
    // Walk the top-level members: key, colon, value, comma.
    let mut i = skip_ws(bytes, open + 1);
    let mut close = None;
    let mut servers_open = None;
    if bytes.get(i) == Some(&b'}') {
        close = Some(i);
    }
    while close.is_none() {
        let key_end = skip_string(bytes, i)?;
        let key: String = serde_json::from_str(&raw[i..key_end]).ok()?;
        i = skip_ws(bytes, key_end);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        let value = skip_ws(bytes, i + 1);
        if key == "mcpServers" && bytes.get(value) == Some(&b'{') {
            servers_open = Some(value);
        }
        i = skip_ws(bytes, skip_value(bytes, value)?);
        match bytes.get(i) {
            Some(b',') => i = skip_ws(bytes, i + 1),
            Some(b'}') => close = Some(i),
            _ => return None,
        }
    }
    let close = close?;
    let out = match servers_open {
        Some(at) => {
            let inner = skip_ws(bytes, at + 1);
            let sep = if bytes.get(inner) == Some(&b'}') {
                ""
            } else {
                ","
            };
            format!(
                "{}\"dreamd\":{entry}{sep}{}",
                &raw[..at + 1],
                &raw[at + 1..]
            )
        }
        None => {
            let empty = skip_ws(bytes, open + 1) == close;
            let sep = if empty { "" } else { "," };
            // Before any whitespace that precedes the closing brace, so a
            // pretty file keeps its last line break where it was.
            let mut at = close;
            while at > open + 1 && bytes[at - 1].is_ascii_whitespace() {
                at -= 1;
            }
            format!(
                "{}{sep}\"mcpServers\":{{\"dreamd\":{entry}}}{}",
                &raw[..at],
                &raw[at..]
            )
        }
    };
    // The insert must mean exactly "raw plus the entry".
    let mut want: Value = serde_json::from_str(raw).ok()?;
    let servers = want
        .as_object_mut()?
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()));
    servers
        .as_object_mut()?
        .insert("dreamd".into(), floating_block());
    let got: Value = serde_json::from_str(&out).ok()?;
    (got == want).then_some(out)
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// The index just past the JSON string starting at `i`.
fn skip_string(b: &[u8], i: usize) -> Option<usize> {
    if b.get(i) != Some(&b'"') {
        return None;
    }
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => return Some(j + 1),
            _ => j += 1,
        }
    }
    None
}

/// The index just past the JSON value starting at `i`.
fn skip_value(b: &[u8], i: usize) -> Option<usize> {
    match b.get(i)? {
        b'"' => skip_string(b, i),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut j = i;
            while j < b.len() {
                match b[j] {
                    b'"' => {
                        j = skip_string(b, j)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(j + 1);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            None
        }
        _ => {
            let mut j = i;
            while j < b.len() && !matches!(b[j], b',' | b'}' | b']') && !b[j].is_ascii_whitespace()
            {
                j += 1;
            }
            (j > i).then_some(j)
        }
    }
}

/// Write the planned document, creating parent directories (`.cursor/`) as
/// needed. A no-op for [`Action::AlreadyWired`].
///
/// The write is atomic ([`write_atomic`]) because the target also holds the
/// user's other MCP servers: a truncating write that dies mid-flight would
/// destroy them and leave JSON that no longer parses, which is the
/// [`McpError::Malformed`] case `--force` deliberately cannot clear, so the
/// user would be locked out of their own repair route.
pub(crate) fn apply(planned: &TargetPlan) -> Result<(), McpError> {
    let Some(contents) = planned.contents.as_deref() else {
        return Ok(());
    };
    let label = planned.label;
    if let Some(parent) = planned.path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| McpError::Io { label, source })?;
    }
    write_atomic(&planned.path, contents.as_bytes())
        .map_err(|source| McpError::Io { label, source })
}

/// 2-space pretty JSON plus a trailing newline. The user's original
/// formatting is deliberately not preserved.
fn render(doc: &Value) -> String {
    let mut rendered =
        serde_json::to_string_pretty(doc).expect("a serde_json::Value always serializes");
    rendered.push('\n');
    rendered
}

/// [`floating_block`] as compact JSON, in the order people write it.
const FLOATING_ENTRY: &str = r#"{"command":"npx","args":["-y","dreamd-mcp"]}"#;

/// The floating-pin block: `npx -y dreamd-mcp`, never a hard `@version`
/// (AGENTS.md `npm-dreamd-mcp-unscoped`).
fn floating_block() -> Value {
    let mut block = Map::new();
    block.insert("command".into(), Value::String("npx".into()));
    block.insert(
        "args".into(),
        Value::Array(vec![
            Value::String("-y".into()),
            Value::String("dreamd-mcp".into()),
        ]),
    );
    Value::Object(block)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reason(v: Verdict) -> String {
        match v {
            Verdict::Compatible => panic!("expected a conflict, got Compatible"),
            Verdict::Conflict(r) => r,
        }
    }

    /// DMD-73: the entry goes in and every other byte stays.
    #[test]
    fn insert_entry_keeps_every_other_byte() {
        let entry = r#""dreamd":{"command":"npx","args":["-y","dreamd-mcp"]}"#;
        let cases = [
            (
                "{\n  \"numStartups\": 3,\n  \"mcpServers\": {\n    \"x\": {\"command\": \"x\"}\n  },\n  \"z\": [1, {\"a\": \"}\"}]\n}\n",
                format!("{{\n  \"numStartups\": 3,\n  \"mcpServers\": {{{entry},\n    \"x\": {{\"command\": \"x\"}}\n  }},\n  \"z\": [1, {{\"a\": \"}}\"}}]\n}}\n"),
            ),
            (
                "{\"mcpServers\": {}}".to_string().leak(),
                format!("{{\"mcpServers\": {{{entry}}}}}"),
            ),
            (
                "{\n  \"b\": \"q\\\"}\",\n  \"a\": null\n}\n",
                format!("{{\n  \"b\": \"q\\\"}}\",\n  \"a\": null,\"mcpServers\":{{{entry}}}\n}}\n"),
            ),
            ("{}", format!("{{\"mcpServers\":{{{entry}}}}}")),
        ];
        for (raw, want) in cases {
            assert_eq!(insert_entry(raw).as_deref(), Some(want.as_str()), "{raw}");
        }
        assert_eq!(insert_entry("[1]"), None);
        assert_eq!(insert_entry("{\"a\" 1}"), None);
    }

    #[test]
    fn exact_floating_block_is_compatible() {
        let block = json!({"command": "npx", "args": ["-y", "dreamd-mcp"]});
        assert_eq!(classify(&block), Verdict::Compatible);
    }

    #[test]
    fn floating_block_with_extra_args_is_compatible() {
        let block = json!({"command": "npx", "args": ["-y", "dreamd-mcp", "--project-root", "/x"]});
        assert_eq!(classify(&block), Verdict::Compatible);
    }

    #[test]
    fn hard_pinned_package_conflicts() {
        let pinned = json!({"command": "npx", "args": ["-y", "dreamd-mcp@1.2.3"]});
        assert!(reason(classify(&pinned)).contains("dreamd-mcp"));
    }

    #[test]
    fn scoped_package_name_conflicts() {
        let block = json!({"command": "npx", "args": ["-y", "@dataprime1/dreamd-mcp"]});
        assert!(matches!(classify(&block), Verdict::Conflict(_)));
    }

    #[test]
    fn package_name_prefix_conflicts() {
        let block = json!({"command": "npx", "args": ["-y", "dreamd-mcp-foo"]});
        assert!(matches!(classify(&block), Verdict::Conflict(_)));
    }

    #[test]
    fn non_npx_command_conflicts() {
        let block = json!({"command": "cargo", "args": ["run", "-p", "dreamd", "--", "mcp"]});
        assert!(reason(classify(&block)).contains("cargo"));
    }

    #[test]
    fn absolute_binary_command_conflicts() {
        let block = json!({"command": "/usr/local/bin/dreamd", "args": ["mcp"]});
        assert!(reason(classify(&block)).contains("/usr/local/bin/dreamd"));
    }

    #[test]
    fn npx_without_the_package_conflicts() {
        let block = json!({"command": "npx", "args": ["-y", "some-other-mcp"]});
        assert!(matches!(classify(&block), Verdict::Conflict(_)));
    }

    #[test]
    fn missing_command_conflicts() {
        let block = json!({"args": ["-y", "dreamd-mcp"]});
        assert!(matches!(classify(&block), Verdict::Conflict(_)));
    }

    #[test]
    fn non_object_entry_conflicts() {
        assert!(matches!(
            classify(&json!("npx -y dreamd-mcp")),
            Verdict::Conflict(_)
        ));
    }

    #[test]
    fn missing_args_conflicts() {
        let block = json!({"command": "npx"});
        assert!(matches!(classify(&block), Verdict::Conflict(_)));
    }

    #[test]
    fn floating_entry_is_the_floating_block() {
        let parsed: Value = serde_json::from_str(FLOATING_ENTRY).unwrap();
        assert_eq!(parsed, floating_block());
    }

    #[test]
    fn floating_block_is_never_hard_pinned() {
        let block = floating_block();
        assert_eq!(classify(&block), Verdict::Compatible);
        assert_eq!(block["command"], json!("npx"));
        assert_eq!(block["args"], json!(["-y", "dreamd-mcp"]));
    }
}

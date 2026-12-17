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

/// The most hook input read: the capture cap three times over, the same
/// room the daemon's capture route allows for JSON escaping.
const MAX_HOOK_INPUT: u64 = 3 * captures::MAX_CAPTURE_BYTES as u64;

/// `hook.log` is renamed to `hook.log.1` once it passes this size.
const MAX_HOOK_LOG: u64 = 1024 * 1024;

/// One capture made from a Claude Code PostToolUse input (DMD-105).
#[derive(Debug, PartialEq, Eq)]
pub struct HookCapture {
    pub kind: &'static str,
    pub label: String,
    pub content: String,
}

/// Map a Claude Code PostToolUse input to a capture, or `None` for a tool
/// that is not captured or a call with nothing to store.
///
/// * Bash: the output from `tool_response` (`stdout`, then `stderr` under a
///   `[stderr]` line; a plain string is taken as it is; any other object is
///   stored as JSON), labelled with the command. Kind `tool_output`.
/// * Edit, MultiEdit, Write: a diff built from `tool_input`, because their
///   `tool_response` does not carry the text. Write has no old text, so every
///   line is an addition. Kind `diff`, labelled with the tool and path.
///
/// Content over [`captures::MAX_CAPTURE_BYTES`] is cut at a line (or char)
/// boundary and the label says `(truncated)`.
pub fn claude_code_capture(input: &serde_json::Value) -> Option<HookCapture> {
    let tool = input.get("tool_name")?.as_str()?;
    let tool_input = input.get("tool_input");
    let str_at = |v: Option<&serde_json::Value>, key: &str| {
        v.and_then(|v| v.get(key))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    let cwd = input.get("cwd").and_then(serde_json::Value::as_str);
    let (kind, label, content) = match tool {
        "Bash" => {
            let response = input.get("tool_response")?;
            let content = match response {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Object(o)
                    if !o.contains_key("stdout") && !o.contains_key("stderr") =>
                {
                    // A shape this version does not know: keep it whole.
                    serde_json::to_string_pretty(response).ok()?
                }
                serde_json::Value::Object(_) => {
                    let stdout = str_at(Some(response), "stdout").unwrap_or_default();
                    let stderr = str_at(Some(response), "stderr").unwrap_or_default();
                    let mut text = stdout;
                    if !stderr.is_empty() {
                        if !text.is_empty() && !text.ends_with('\n') {
                            text.push('\n');
                        }
                        text.push_str("[stderr]\n");
                        text.push_str(&stderr);
                    }
                    text
                }
                _ => return None,
            };
            let command = str_at(tool_input, "command").unwrap_or_default();
            (
                "tool_output",
                format!("$ {}", first_line(&command)),
                content,
            )
        }
        "Edit" | "MultiEdit" | "Write" => {
            let path = str_at(tool_input, "file_path")?;
            let shown = relative_to(&path, cwd);
            let mut diff = format!("--- a/{shown}\n+++ b/{shown}\n");
            match tool {
                "Edit" => {
                    let old = str_at(tool_input, "old_string").unwrap_or_default();
                    let new = str_at(tool_input, "new_string").unwrap_or_default();
                    let all = tool_input
                        .and_then(|v| v.get("replace_all"))
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    push_hunk(
                        &mut diff,
                        if all { "@@ replace_all @@" } else { "@@" },
                        &old,
                        &new,
                    );
                }
                "MultiEdit" => {
                    let edits = tool_input
                        .and_then(|v| v.get("edits"))
                        .and_then(serde_json::Value::as_array)?;
                    for (n, edit) in edits.iter().enumerate() {
                        let old = str_at(Some(edit), "old_string").unwrap_or_default();
                        let new = str_at(Some(edit), "new_string").unwrap_or_default();
                        push_hunk(&mut diff, &format!("@@ edit {} @@", n + 1), &old, &new);
                    }
                }
                _ => {
                    let content = str_at(tool_input, "content").unwrap_or_default();
                    push_hunk(&mut diff, "@@ write @@", "", &content);
                }
            }
            ("diff", format!("{tool} {shown}"), diff)
        }
        _ => return None,
    };
    if content.trim().is_empty() {
        return None;
    }
    let (content, cut) = cap(content);
    let label = if cut {
        format!("{label} (truncated)")
    } else {
        label
    };
    Some(HookCapture {
        kind,
        label,
        content,
    })
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}

fn relative_to(path: &str, cwd: Option<&str>) -> String {
    cwd.and_then(|cwd| Path::new(path).strip_prefix(cwd).ok())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| path.to_string())
}

fn push_hunk(diff: &mut String, header: &str, old: &str, new: &str) {
    diff.push_str(header);
    diff.push('\n');
    for line in old.lines() {
        diff.push('-');
        diff.push_str(line);
        diff.push('\n');
    }
    for line in new.lines() {
        diff.push('+');
        diff.push_str(line);
        diff.push('\n');
    }
}

/// Cut `content` to the capture cap, at the last newline inside it when
/// there is one, else at a char boundary.
fn cap(mut content: String) -> (String, bool) {
    let max = captures::MAX_CAPTURE_BYTES;
    if content.len() <= max {
        return (content, false);
    }
    let mut end = max;
    while !content.is_char_boundary(end) {
        end -= 1;
    }
    if let Some(nl) = content[..end].rfind('\n') {
        end = nl + 1;
    }
    content.truncate(end);
    (content, true)
}

/// `dreamd capture --hook claude-code`: read one PostToolUse input on stdin
/// and store what [`claude_code_capture`] makes of it.
///
/// Never fails: Claude Code shows a non-zero exit to the user, so every
/// problem is appended to `.agent/captures/hook.log` instead, and the caller
/// exits 0. Prints nothing. The project is found from the input's `cwd`,
/// else `CLAUDE_PROJECT_DIR`, else the process directory; with no `.agent/`
/// there is nowhere to store or log, and the hook does nothing.
pub fn run_hook(cwd: &Path, project_dir: Option<&Path>, input: impl Read) {
    let mut bytes = Vec::new();
    let read = input.take(MAX_HOOK_INPUT + 1).read_to_end(&mut bytes);
    let parsed = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
    let input_cwd = parsed
        .as_ref()
        .and_then(|v| v.get("cwd"))
        .and_then(serde_json::Value::as_str)
        .map(Path::new);
    let root = [input_cwd, project_dir, Some(cwd)]
        .into_iter()
        .flatten()
        .find_map(|dir| AgentRoot::discover(dir).ok());
    let Some(root) = root else {
        return;
    };
    let tool = parsed
        .as_ref()
        .and_then(|v| v.get("tool_name"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("?")
        .to_string();
    let mut log = Vec::new();
    match (read, parsed) {
        (Err(e), _) => log.push(format!("could not read the hook input: {e}")),
        (Ok(_), _) if bytes.len() as u64 > MAX_HOOK_INPUT => log.push(format!(
            "hook input over {MAX_HOOK_INPUT} bytes; nothing stored"
        )),
        (Ok(_), None) => log.push("hook input is not JSON; nothing stored".to_string()),
        (Ok(_), Some(value)) => {
            if let Some(capture) = claude_code_capture(&value) {
                if let Err(e) = store(&root, capture, &mut log) {
                    log.push(format!("capture failed: {e}"));
                }
            }
        }
    }
    if !log.is_empty() {
        let _ = append_hook_log(&root, &tool, &log);
    }
}

fn store(
    root: &AgentRoot,
    capture: HookCapture,
    log: &mut Vec<String>,
) -> Result<(), CaptureError> {
    let body = CaptureBody {
        content: capture.content,
        kind: capture.kind.to_string(),
        label: Some(capture.label),
        source_harness: "claude-code".to_string(),
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let res = rt.block_on(captures::send_or_store(root, body, log));
    res.map(|_| ())
}

fn append_hook_log(root: &AgentRoot, tool: &str, lines: &[String]) -> std::io::Result<()> {
    let dir = captures::ensure_captures_dir(root)?;
    let path = dir.join("hook.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_HOOK_LOG) {
        let _ = std::fs::rename(&path, dir.join("hook.log.1"));
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut text = String::new();
    for line in lines {
        text.push_str(&format!("{now} tool={tool} {line}\n"));
    }
    f.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bash_output_with_stderr() {
        let c = claude_code_capture(&json!({
            "tool_name": "Bash",
            "tool_input": {"command": "cargo test\n# second line"},
            "tool_response": {"stdout": "ok", "stderr": "warning: x\n", "interrupted": false}
        }))
        .unwrap();
        assert_eq!(c.kind, "tool_output");
        assert_eq!(c.label, "$ cargo test");
        assert_eq!(c.content, "ok\n[stderr]\nwarning: x\n");
    }

    #[test]
    fn bash_string_response_and_empty_output() {
        let c = claude_code_capture(&json!({
            "tool_name": "Bash", "tool_input": {"command": "ls"}, "tool_response": "a\nb\n"
        }))
        .unwrap();
        assert_eq!(c.content, "a\nb\n");
        assert!(claude_code_capture(&json!({
            "tool_name": "Bash", "tool_input": {"command": "true"},
            "tool_response": {"stdout": "", "stderr": ""}
        }))
        .is_none());
    }

    #[test]
    fn edit_is_a_diff_from_tool_input() {
        let c = claude_code_capture(&json!({
            "tool_name": "Edit",
            "cwd": "/repo",
            "tool_input": {"file_path": "/repo/src/a.rs", "old_string": "let x = 1;", "new_string": "let x = 2;\nlet y = 3;"},
            "tool_response": {"filePath": "/repo/src/a.rs"}
        }))
        .unwrap();
        assert_eq!(c.kind, "diff");
        assert_eq!(c.label, "Edit src/a.rs");
        assert_eq!(
            c.content,
            "--- a/src/a.rs\n+++ b/src/a.rs\n@@\n-let x = 1;\n+let x = 2;\n+let y = 3;\n"
        );
    }

    #[test]
    fn multiedit_and_write() {
        let c = claude_code_capture(&json!({
            "tool_name": "MultiEdit",
            "tool_input": {"file_path": "/x/b.md", "edits": [
                {"old_string": "a", "new_string": "b"},
                {"old_string": "c", "new_string": "d", "replace_all": true}
            ]}
        }))
        .unwrap();
        assert_eq!(
            c.content,
            "--- a//x/b.md\n+++ b//x/b.md\n@@ edit 1 @@\n-a\n+b\n@@ edit 2 @@\n-c\n+d\n"
        );
        let w = claude_code_capture(&json!({
            "tool_name": "Write", "cwd": "/x",
            "tool_input": {"file_path": "/x/new.txt", "content": "hello\n"},
            "tool_response": {"filePath": "/x/new.txt", "type": "create"}
        }))
        .unwrap();
        assert_eq!(w.label, "Write new.txt");
        assert_eq!(
            w.content,
            "--- a/new.txt\n+++ b/new.txt\n@@ write @@\n+hello\n"
        );
    }

    #[test]
    fn other_tools_are_not_captured() {
        for tool in ["Read", "Grep", "WebFetch", "mcp__dreamd__search_nodes"] {
            assert!(claude_code_capture(&json!({
                "tool_name": tool, "tool_input": {}, "tool_response": "x"
            }))
            .is_none());
        }
    }

    #[test]
    fn over_the_cap_is_cut_at_a_line() {
        let line = "x".repeat(1023) + "\n";
        let big = line.repeat(captures::MAX_CAPTURE_BYTES / 1024 + 2);
        let c = claude_code_capture(&json!({
            "tool_name": "Bash", "tool_input": {"command": "yes"}, "tool_response": big
        }))
        .unwrap();
        assert!(c.content.len() <= captures::MAX_CAPTURE_BYTES);
        assert!(c.content.ends_with('\n'));
        assert_eq!(c.label, "$ yes (truncated)");
    }
}

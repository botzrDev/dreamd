//! DMD-11: a note with an `x_source` code pointer recalls as CITED, with
//! its pointer, through the real binary: appended by `dreamd mcp`
//! (`append_node`), then read by `search_nodes`, `dreamd recall` and
//! `dreamd blame --json`. A malformed pointer is `-32602`.
//!
//! Every child gets `HOME` set to a tempdir and `DREAMD_LOG=off`, and has
//! `DREAMD_SOCK` removed, so `dreamd mcp` runs in process. git runs with no
//! system or global config. Helpers copied from `forget_copies.rs` (test
//! files share no helpers).

#![cfg(unix)]

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(30);
const MARK: &str = "srcptrq11marker";
const SERVER_RS: &str = "use std::net::SocketAddr;\n\npub fn addr() -> SocketAddr {\n    // The dev server port.\n    SocketAddr::from(([127, 0, 0, 1], 8081))\n}\n";

/// `cmd` in `project`, with the test's environment rules for dreamd and git.
fn isolated(mut cmd: Command, project: &Path, home: &Path) -> Command {
    cmd.current_dir(project)
        .env("HOME", home)
        .env("DREAMD_LOG", "off")
        .env_remove("DREAMD_SOCK")
        .env_remove("DREAMD_LAUNCHER")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "user")
        .env("GIT_AUTHOR_EMAIL", "user@example.com")
        .env("GIT_COMMITTER_NAME", "user")
        .env("GIT_COMMITTER_EMAIL", "user@example.com");
    cmd
}

fn dreamd(project: &Path, home: &Path) -> Command {
    isolated(Command::new(env!("CARGO_BIN_EXE_dreamd")), project, home)
}

fn run(project: &Path, home: &Path, args: &[&str]) -> Output {
    dreamd(project, home)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("run dreamd {args:?}: {e}"))
}

fn git(project: &Path, home: &Path, args: &[&str]) -> String {
    let mut cmd = isolated(Command::new("git"), project, home);
    let out = cmd
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("run git {args:?}: {e}"));
    assert!(out.status.success(), "git {args:?}: {}", describe(&out));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn describe(out: &Output) -> String {
    format!(
        "exit={:?}\nstdout={}\nstderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn wait_or_kill(child: &mut Child, secs: u64) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("MCP child did not exit within {secs}s of stdin EOF (orphan risk)");
        }
        std::thread::sleep(Duration::from_millis(50)); // poll process exit
    }
}

/// Stdio MCP child: line-oriented JSON-RPC over piped stdin/stdout.
/// Copied from `search_nodes_id.rs`.
struct McpChild {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<String>,
}

impl McpChild {
    fn from_command(mut cmd: Command) -> Self {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn MCP child");
        let stdout = child.stdout.take().expect("child stdout");
        let stdin = child.stdin.take().expect("child stdin");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(l) if !l.is_empty() => {
                        if tx.send(l).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            rx,
        }
    }

    fn send(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        writeln!(stdin, "{line}").expect("write MCP line");
        stdin.flush().expect("flush MCP stdin");
    }

    fn recv_response(&self, id: u64, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!("timeout waiting for MCP response id={id}");
            }
            let line = self
                .rx
                .recv_timeout(remaining)
                .unwrap_or_else(|e| panic!("recv_timeout waiting for id={id}: {e}"));
            let v: Value = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("invalid JSON from MCP child: {e}; line={line}"));
            if v.get("id").and_then(|i| i.as_u64()) == Some(id) {
                return v;
            }
        }
    }

    /// Close stdin and wait for the server to exit, so it releases the
    /// project writer lock.
    fn close(mut self) {
        drop(self.stdin.take());
        let status = wait_or_kill(&mut self.child, 30);
        assert!(status.success(), "dreamd mcp exit: {status:?}");
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// One MCP session: `initialize`, then each `tools/call` in `calls`, in
/// order. Returns each call's response.
fn mcp_calls(project: &Path, home: &Path, calls: &[(&str, Value)]) -> Vec<Value> {
    let mut cmd = dreamd(project, home);
    cmd.arg("mcp");
    let mut mcp = McpChild::from_command(cmd);
    mcp.send(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"source-pointer","version":"0"}}}"#,
    );
    let init = mcp.recv_response(1, TIMEOUT);
    assert!(init.get("result").is_some(), "initialize: {init}");
    mcp.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    let mut out = Vec::new();
    for (i, (name, args)) in calls.iter().enumerate() {
        let id = i as u64 + 2;
        let req = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": args},
        });
        mcp.send(&req.to_string());
        out.push(mcp.recv_response(id, TIMEOUT));
    }
    mcp.close();
    out
}

fn tool_json(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text content: {resp}"));
    serde_json::from_str(text).unwrap()
}

#[test]
fn a_code_pointer_recalls_as_cited_on_every_cli_surface() {
    let project = tempfile::tempdir().expect("project tempdir");
    let home = tempfile::tempdir().expect("home tempdir");
    let (project, home) = (project.path(), home.path());

    git(project, home, &["init", "-q"]);
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/server.rs"), SERVER_RS).unwrap();
    git(project, home, &["add", "src/server.rs"]);
    git(project, home, &["commit", "-q", "-m", "server"]);
    let commit = git(project, home, &["rev-parse", "HEAD"]).trim().to_owned();
    let lines: Vec<&str> = SERVER_RS.split_inclusive('\n').collect();
    let sha = sha256_hex(lines[3..5].concat().as_bytes());
    let init = run(project, home, &["init"]);
    assert!(init.status.success(), "dreamd init: {}", describe(&init));

    let pointer = serde_json::json!({
        "kind": "code", "commit": commit, "path": "src/server.rs",
        "lines": "4-5", "sha256": sha,
    });
    let append = |content: &str, x_source: Value| {
        serde_json::json!({
            "content": content, "source_harness": "claude-code",
            "skill_action": "rust::http::port", "pain": 6, "importance": 7,
            "x_source": x_source,
        })
    };
    let resps = mcp_calls(
        project,
        home,
        &[
            (
                "append_node",
                append(
                    &format!("{MARK} bad"),
                    serde_json::json!({"kind": "code", "commit": commit}),
                ),
            ),
            (
                "append_node",
                append(
                    &format!("The dev server port is 8080 ({MARK})"),
                    pointer.clone(),
                ),
            ),
            ("search_nodes", serde_json::json!({"query": MARK, "k": 5})),
        ],
    );
    assert_eq!(resps[0]["error"]["code"], -32602, "{}", resps[0]);
    assert!(
        resps[0]["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("x_source must be an object"),
        "{}",
        resps[0]
    );
    let id = tool_json(&resps[1])["id"].as_str().unwrap().to_owned();
    let found = tool_json(&resps[2]);
    let hits = found["results"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{found}");
    assert_eq!(hits[0]["id"], id.as_str(), "{found}");
    assert_eq!(hits[0]["tier"], "CITED", "{found}");
    assert_eq!(hits[0]["x_source"], pointer, "{found}");

    // `dreamd recall`: the tier column and the sources block.
    let recall = run(project, home, &["recall", MARK]);
    assert!(recall.status.success(), "recall: {}", describe(&recall));
    let table = String::from_utf8_lossy(&recall.stdout);
    let row = table
        .lines()
        .find(|l| l.contains(&id))
        .unwrap_or_else(|| panic!("{table}"));
    assert!(row.ends_with("| CITED |"), "{table}");
    assert!(
        table.contains(&format!("[#1] {id} CITED code src/server.rs:4-5 @{commit}")),
        "{table}"
    );

    // `dreamd blame --json`: `tier` and `x_source` on the row.
    let blame = run(project, home, &["blame", MARK, "--json"]);
    assert!(blame.status.success(), "blame: {}", describe(&blame));
    let rows: Value = serde_json::from_slice(&blame.stdout).unwrap();
    assert_eq!(rows[0]["tier"], "CITED", "{rows}");
    assert_eq!(rows[0]["x_source"], pointer, "{rows}");

    // The file changes and is committed: the pointer names its commit, so
    // the note is still CITED.
    std::fs::write(
        project.join("src/server.rs"),
        SERVER_RS.replace("8081", "9090"),
    )
    .unwrap();
    git(project, home, &["commit", "-q", "-am", "port"]);
    let recall = run(project, home, &["recall", MARK]);
    assert!(
        String::from_utf8_lossy(&recall.stdout).contains("| CITED |"),
        "{}",
        describe(&recall)
    );
}

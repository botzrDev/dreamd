//! `dreamd forget` clears the copies dreamd keeps and reports the ones it
//! cannot reach.
//!
//! The repro: a git project, `dreamd init`, an `append_node` with a unique
//! marker, `dreamd dream --no-llm` (whose autosnap object holds the event),
//! then `dreamd forget <id> --proof`, committing `.agent` after each step.
//! Before this change the marker stayed in `.agent/.dreamd/branches/objects/`
//! and the receipt said nothing about git history.
//!
//! Asserts:
//! - `--dry-run` changes no byte under `.agent/` and no git ref;
//! - after the forget, no file under `.agent/.dreamd/` holds the marker;
//! - the receipt (`forget-receipt/1.2`) lists the git commits that still
//!   hold the event under `remaining`, and holds no content;
//! - the rescan after the forget reads the store and finds it clear
//!   (`verified: complete_in_store`), and the receipt says so;
//! - a copy an agent wrote into `working/WORKSPACE.md` is reported, left as
//!   it is, and makes the forget exit 3 with `verified: partial`;
//! - an event a dream cycle already moved to the decay archive is forgotten
//!   there through the real binary: `removed=true` (DMD-10), `cleared: decay_archive`
//!   in the output and the receipt, and after both forgets neither marker nor
//!   id is left under `.agent/` outside the provenance ledger (DMD-80).
//!
//! Subprocess test in the shape of `search_nodes_id.rs` (test files share no
//! helpers, so the stdio MCP harness is copied). Every child gets `HOME` set
//! to a tempdir and `DREAMD_LOG=off`, and has `DREAMD_SOCK` removed, so
//! `dreamd mcp` runs in process. git runs with no system or global config.

#![cfg(unix)]

use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const LOG: &str = ".agent/episodic/AGENT_LEARNINGS.jsonl";
const MARK: &str = "fgtcopiesq4marker";
/// The marker of the event that decay archives before it is forgotten.
const ARCHIVED_MARK: &str = "fgtarchivedq7marker";
/// Its id, written by hand. A ULID from 2016, so the minter never collides.
const ARCHIVED_ID: &str = "evt_01ARZ3NDEKTSV4RRFFQ69G5FV7";
const TIMEOUT: Duration = Duration::from_secs(30);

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

/// `git add -A` and commit, when there is anything to commit.
fn commit(project: &Path, home: &Path, message: &str) {
    git(project, home, &["add", "-A"]);
    if !git(project, home, &["status", "--porcelain"]).is_empty() {
        git(project, home, &["commit", "-q", "-m", message]);
    }
}

fn describe(out: &Output) -> String {
    format!(
        "exit={:?}\nstdout={}\nstderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn holds(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

/// Every regular file under `dir`, with its bytes.
fn tree(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            tree(&path, out);
        } else if meta.is_file() {
            out.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
}

fn files_holding(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut files = BTreeMap::new();
    tree(dir, &mut files);
    files
        .into_iter()
        .filter(|(_, bytes)| holds(bytes, needle))
        .map(|(path, _)| path)
        .collect()
}

/// Every commit reachable from any ref whose log holds `id`, as full ids,
/// oldest first.
fn commits_holding(project: &Path, home: &Path, id: &str) -> Vec<String> {
    git(
        project,
        home,
        &["rev-list", "--all", "--topo-order", "--reverse"],
    )
    .lines()
    .filter(|commit| {
        let mut cmd = isolated(Command::new("git"), project, home);
        let out = cmd
            .args(["show", &format!("{commit}:{LOG}")])
            .output()
            .unwrap();
        out.status.success() && holds(&out.stdout, id)
    })
    .map(str::to_string)
    .collect()
}

/// Wait up to `secs` for `child` to exit; kill + panic on timeout.
/// Copied from `mcp_coexistence.rs`.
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

/// Append one learning through `append_node` and return the minted id.
fn append(project: &Path, home: &Path) -> String {
    append_with(
        project,
        home,
        &format!("Staging Postgres listens on port 6543 ({MARK})"),
        "python::config::db_port",
    )
}

/// Append `content` under `skill_action` through `append_node` and return the
/// minted id.
fn append_with(project: &Path, home: &Path, content: &str, skill_action: &str) -> String {
    let mut cmd = dreamd(project, home);
    cmd.arg("mcp");
    let mut mcp = McpChild::from_command(cmd);
    mcp.send(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"forget-copies","version":"0"}}}"#,
    );
    let init = mcp.recv_response(1, TIMEOUT);
    assert!(init.get("result").is_some(), "initialize: {init}");
    mcp.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "append_node",
            "arguments": {
                "content": content,
                "source_harness": "claude-code",
                "skill_action": skill_action,
                "pain": 8,
                "importance": 9,
            },
        },
    });
    mcp.send(&req.to_string());
    let resp = mcp.recv_response(2, TIMEOUT);
    assert_ne!(resp["result"]["isError"], Value::Bool(true), "{resp}");
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let body: Value = serde_json::from_str(text).unwrap();
    let id = body["id"].as_str().unwrap().to_string();
    mcp.close();
    id
}

#[test]
fn forget_clears_dreamds_copies_and_reports_the_git_commits() {
    let project = tempfile::tempdir().expect("project tempdir");
    let home = tempfile::tempdir().expect("home tempdir");
    let (project, home) = (project.path(), home.path());
    let dreamd_dir = project.join(".agent/.dreamd");

    // 1. git init, dreamd init, commit .agent.
    git(project, home, &["init", "-q"]);
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"forget_copies\"\nversion = \"0.0.0\"\n",
    )
    .unwrap();
    let init = run(project, home, &["init"]);
    assert!(init.status.success(), "dreamd init: {}", describe(&init));
    commit(project, home, "init");

    // 2. append_node with the marker, commit.
    let id = append(project, home);
    commit(project, home, "append");

    // 3. dream --no-llm, commit. Its autosnap object holds the event.
    let dream = run(project, home, &["dream", "--no-llm"]);
    assert!(dream.status.success(), "dream: {}", describe(&dream));
    commit(project, home, "dream");
    assert!(
        !files_holding(&dreamd_dir.join("branches/objects"), MARK).is_empty(),
        "the autosnap holds the marker before the forget"
    );
    let expected_commits = commits_holding(project, home, &id);
    assert!(!expected_commits.is_empty());
    // A named branch, taken while the event is in the log. `dreamd memory` is
    // deprecated, and still ships: forget must clear what it stored. It takes
    // an autosnap too, often in the cycle's second. Its ref then takes a
    // suffixed name and leaves the cycle's ref alone (DMD-112), so forget
    // clears both objects now; no step past the second is needed.
    let branch = run(project, home, &["memory", "branch", "keep"]);
    assert!(
        branch.status.success(),
        "memory branch: {}",
        describe(&branch)
    );

    // --dry-run writes nothing: no byte under .agent/, no git ref.
    let mut agent_before = BTreeMap::new();
    tree(&project.join(".agent"), &mut agent_before);
    let refs_before = git(project, home, &["show-ref"]);
    let dry = run(project, home, &["forget", &id, "--dry-run"]);
    assert!(dry.status.success(), "dry run: {}", describe(&dry));
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.starts_with("would_remove=true "), "{dry_out}");
    assert!(
        dry_out.contains("would_touch: .agent/.dreamd/branches/objects/"),
        "{dry_out}"
    );
    assert!(
        dry_out.contains("would_touch: .agent/.dreamd/branches/refs/"),
        "{dry_out}"
    );
    assert!(dry_out.contains("remaining: git_history "), "{dry_out}");
    let mut agent_after = BTreeMap::new();
    tree(&project.join(".agent"), &mut agent_after);
    assert!(
        agent_after == agent_before,
        "dry run changed .agent/: {:?}",
        agent_after
            .keys()
            .chain(agent_before.keys())
            .filter(|k| agent_after.get(*k) != agent_before.get(*k))
            .collect::<Vec<_>>()
    );
    assert_eq!(git(project, home, &["show-ref"]), refs_before);

    // 4. forget with a receipt, commit.
    let receipt = home.join("receipt.json");
    let forget = run(
        project,
        home,
        &["forget", &id, "--proof", receipt.to_str().unwrap()],
    );
    assert!(forget.status.success(), "forget: {}", describe(&forget));
    let out = String::from_utf8_lossy(&forget.stdout);
    let err = String::from_utf8_lossy(&forget.stderr);
    assert!(out.starts_with("removed=true "), "{out}");
    let cleared = out
        .lines()
        .find_map(|l| l.strip_prefix("cleared: "))
        .unwrap_or_else(|| panic!("no cleared line: {out}"));
    assert!(cleared.contains("live_log"), "{out}");
    assert!(cleared.contains("branch_objects"), "{out}");
    let verified = out
        .lines()
        .find_map(|l| l.strip_prefix("verified: "))
        .unwrap_or_else(|| panic!("no verified line: {out}"));
    assert!(verified.starts_with("complete_in_store "), "{out}");
    assert!(verified.contains(" text=checked"), "{out}");
    assert!(!out.contains("still_present:"), "{out}");
    assert!(
        out.lines()
            .any(|l| l.starts_with("not_checked: ") && l.contains("mcp_client_transcripts")),
        "{out}"
    );
    assert!(err.contains("git filter-repo --blob-callback"), "{err}");
    assert!(
        err.contains("clones, forks and remotes keep their copies"),
        "{err}"
    );
    commit(project, home, "forget");

    // The marker is gone from .agent/.dreamd/ and from the live log. The id
    // stays only in the provenance ledger's old edges.
    assert_eq!(files_holding(&dreamd_dir, MARK), Vec::<PathBuf>::new());
    assert!(!holds(&std::fs::read(project.join(LOG)).unwrap(), MARK));
    let id_holders: Vec<PathBuf> = files_holding(&project.join(".agent"), &id)
        .into_iter()
        .filter(|p| !p.starts_with(dreamd_dir.join("provenance")))
        .collect();
    assert_eq!(id_holders, Vec::<PathBuf>::new());
    // Every ref survives, and checking one out does not bring the event back.
    let mut refs: Vec<String> = std::fs::read_dir(dreamd_dir.join("branches/refs"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    refs.sort();
    assert!(refs.contains(&"keep".to_string()), "{refs:?}");
    assert!(refs.iter().any(|r| r.starts_with("snap-")), "{refs:?}");

    // The receipt: 1.2, signed, the git commits under `remaining`, the rescan, no
    // content.
    let text = std::fs::read_to_string(&receipt).unwrap();
    assert!(!holds(text.as_bytes(), MARK), "{text}");
    // The content's words, not its bare port number: the receipt holds hex
    // (git commit ids, the root, the signature and its key), a few hundred
    // random hex characters, so "6543" turns up in it about once in a few
    // hundred runs (DMD-124).
    assert!(!text.contains("port 6543"), "{text}");
    assert!(!text.contains("Postgres"), "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["schema_version"], "forget-receipt/1.2");
    // Signed with the key in the test's home, never one in the store (DMD-38).
    let key: Value =
        serde_json::from_slice(&std::fs::read(home.join(".agent/provenance_key.json")).unwrap())
            .unwrap();
    assert_eq!(v["signature"]["alg"], "ed25519");
    assert_eq!(v["signature"]["public_key"], key["public_key"]);
    assert_eq!(v["verification"]["status"], "complete_in_store");
    assert_eq!(v["verification"]["text"], "checked");
    assert_eq!(v["verification"]["still_present"], serde_json::json!([]));
    assert!(v["verification"]["files_read"].as_u64().unwrap() > 0);
    assert!(v["verification"]["kept_by_design"]
        .as_array()
        .unwrap()
        .iter()
        .all(|f| f["area"] == "ledger" && f["match"] == "id"));
    assert!(v["verification"]["not_checked"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p == "git_history_contents"));
    assert_eq!(v["event_id"], id.as_str());
    assert_eq!(v["removed"], true);
    let cleared: Vec<&str> = v["cleared"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert!(cleared.contains(&"live_log") && cleared.contains(&"branch_objects"));
    let remaining = v["remaining"].as_array().unwrap();
    let git_entry = remaining
        .iter()
        .find(|r| r["place"] == "git_history")
        .unwrap_or_else(|| panic!("no git_history in remaining: {text}"));
    assert_eq!(
        git_entry["commits"].as_u64().unwrap() as usize,
        expected_commits.len()
    );
    assert_eq!(git_entry["first"], expected_commits[0].as_str());
    assert_eq!(
        git_entry["last"],
        expected_commits[expected_commits.len() - 1].as_str()
    );
    assert_eq!(
        git_entry["paths"],
        serde_json::json!([".agent/episodic/AGENT_LEARNINGS.jsonl"])
    );
    // The commit made after the forget does not hold the event.
    assert_eq!(commits_holding(project, home, &id), expected_commits);

    for name in &refs {
        let checkout = run(project, home, &["memory", "checkout", name]);
        assert!(
            checkout.status.success(),
            "checkout {name}: {}",
            describe(&checkout)
        );
        let log = std::fs::read(project.join(LOG)).unwrap();
        assert!(
            !holds(&log, MARK),
            "checkout of {name} brought the event back"
        );
        assert!(!holds(&log, &id), "checkout of {name} brought the id back");
    }
}

#[test]
fn a_copy_an_agent_wrote_is_reported_and_left_in_place() {
    let project = tempfile::tempdir().expect("project tempdir");
    let home = tempfile::tempdir().expect("home tempdir");
    let (project, home) = (project.path(), home.path());

    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"forget_partial\"\nversion = \"0.0.0\"\n",
    )
    .unwrap();
    let init = run(project, home, &["init"]);
    assert!(init.status.success(), "dreamd init: {}", describe(&init));
    let id = append(project, home);
    // An agent copied the memory into its scratch file.
    let workspace = project.join(".agent/working/WORKSPACE.md");
    let mut notes = std::fs::read_to_string(&workspace).unwrap_or_default();
    notes.push_str(&format!(
        "\n- Staging Postgres listens on port 6543 ({MARK})\n"
    ));
    std::fs::write(&workspace, &notes).unwrap();

    let receipt = home.join("receipt.json");
    let forget = run(
        project,
        home,
        &["forget", &id, "--proof", receipt.to_str().unwrap()],
    );
    assert_eq!(
        forget.status.code(),
        Some(3),
        "forget: {}",
        describe(&forget)
    );
    let out = String::from_utf8_lossy(&forget.stdout);
    let err = String::from_utf8_lossy(&forget.stderr);
    assert!(out.starts_with("removed=true "), "{out}");
    assert!(out.contains("\nverified: partial "), "{out}");
    assert!(
        out.contains("still_present: agent_files .agent/working/WORKSPACE.md match=text"),
        "{out}"
    );
    assert!(err.contains("see the still_present lines"), "{err}");
    // The live log is clear; the agent's file is not edited.
    assert!(!holds(&std::fs::read(project.join(LOG)).unwrap(), MARK));
    assert_eq!(std::fs::read_to_string(&workspace).unwrap(), notes);

    let text = std::fs::read_to_string(&receipt).unwrap();
    assert!(!holds(text.as_bytes(), MARK), "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["verification"]["status"], "partial");
    assert_eq!(
        v["verification"]["still_present"],
        serde_json::json!([{
            "area": "agent_files",
            "path": ".agent/working/WORKSPACE.md",
            "match": "text",
        }])
    );
}

/// An agent copied only part of the memory, its marker, into its scratch
/// file. The rescan reports the file as holding a fragment of the text, and
/// the receipt does not say `complete_in_store` (DMD-160).
#[test]
fn part_of_a_memory_an_agent_copied_is_reported() {
    let project = tempfile::tempdir().expect("project tempdir");
    let home = tempfile::tempdir().expect("home tempdir");
    let (project, home) = (project.path(), home.path());

    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"forget_fragment\"\nversion = \"0.0.0\"\n",
    )
    .unwrap();
    let init = run(project, home, &["init"]);
    assert!(init.status.success(), "dreamd init: {}", describe(&init));
    let id = append(project, home);
    let workspace = project.join(".agent/working/WORKSPACE.md");
    let mut notes = std::fs::read_to_string(&workspace).unwrap_or_default();
    notes.push_str(&format!("\nNote copied by an agent: {MARK}\n"));
    std::fs::write(&workspace, &notes).unwrap();

    let receipt = home.join("receipt.json");
    let forget = run(
        project,
        home,
        &["forget", &id, "--proof", receipt.to_str().unwrap()],
    );
    assert_eq!(
        forget.status.code(),
        Some(3),
        "forget: {}",
        describe(&forget)
    );
    let out = String::from_utf8_lossy(&forget.stdout);
    assert!(out.contains("\nverified: partial "), "{out}");
    assert!(
        out.contains("still_present: agent_files .agent/working/WORKSPACE.md match=text_fragment"),
        "{out}"
    );
    assert_eq!(std::fs::read_to_string(&workspace).unwrap(), notes);

    let text = std::fs::read_to_string(&receipt).unwrap();
    assert!(!holds(text.as_bytes(), MARK), "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["verification"]["status"], "partial");
    assert_eq!(
        v["verification"]["still_present"],
        serde_json::json!([{
            "area": "agent_files",
            "path": ".agent/working/WORKSPACE.md",
            "match": "text_fragment",
        }])
    );
}

/// One log line, written by hand as an import may: a record 95 days old, past
/// the 90-day decay gate. Same shape as `decay_pinned_duplicate.rs`.
fn old_line(id: &str, content: &str) -> String {
    let timestamp = chrono::Utc::now() - chrono::Duration::days(95);
    let record = serde_json::json!({
        "schema_version": "1.0.0",
        "id": id,
        "timestamp": timestamp.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "pain": 7.0,
        "importance": 7.0,
        "pinned": false,
        "skill_action": "ops::archive::old_note",
        "source_harness": "claude-code",
        "content": content,
    });
    format!("{record}\n")
}

/// DMD-80 (lcl DRM-179, DRM-168 acceptance item 1): an event that a dream
/// cycle already moved to the decay archive is forgotten there through the
/// real binary, next to a live event forgotten the ordinary way.
#[test]
fn an_event_in_the_decay_archive_is_forgotten_there() {
    let project = tempfile::tempdir().expect("project tempdir");
    let home = tempfile::tempdir().expect("home tempdir");
    let (project, home) = (project.path(), home.path());
    let agent = project.join(".agent");
    let snapshots = agent.join(".dreamd/snapshots");

    git(project, home, &["init", "-q"]);
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"forget_archived\"\nversion = \"0.0.0\"\n",
    )
    .unwrap();
    let init = run(project, home, &["init"]);
    assert!(init.status.success(), "dreamd init: {}", describe(&init));
    commit(project, home, "init");

    // A live marked event through append_node, then a second marked event
    // 95 days old, appended to the log by hand.
    let live_id = append(project, home);
    let mut log = std::fs::read_to_string(project.join(LOG)).unwrap();
    log.push_str(&old_line(
        ARCHIVED_ID,
        &format!("The nightly export used bucket q7-exports ({ARCHIVED_MARK})"),
    ));
    std::fs::write(project.join(LOG), &log).unwrap();
    commit(project, home, "append");

    // The cycle's decay moves the old event to .agent/.dreamd/snapshots/<date>.jsonl.
    let dream = run(project, home, &["dream", "--no-llm"]);
    assert!(dream.status.success(), "dream: {}", describe(&dream));
    commit(project, home, "dream");
    let live_log = std::fs::read(project.join(LOG)).unwrap();
    assert!(
        !holds(&live_log, ARCHIVED_ID),
        "decay took the old event out of the live log"
    );
    assert!(holds(&live_log, &live_id), "the fresh event stays live");
    let archived_in = files_holding(&snapshots, ARCHIVED_ID);
    assert_eq!(
        archived_in.len(),
        1,
        "the old event is in one decay archive file: {archived_in:?}"
    );
    let archive_name = archived_in[0].file_name().unwrap().to_string_lossy();
    assert!(
        archive_name.ends_with(".jsonl"),
        "archive file is <date>.jsonl: {archive_name}"
    );
    assert!(holds(
        &std::fs::read(&archived_in[0]).unwrap(),
        ARCHIVED_MARK
    ));

    // DMD-10: exact recall returns the archived event, marked, and default
    // recall does not.
    let exact = run(project, home, &["recall", ARCHIVED_MARK, "--exact"]);
    assert!(
        exact.status.success(),
        "recall --exact: {}",
        describe(&exact)
    );
    let exact_out = String::from_utf8_lossy(&exact.stdout);
    assert!(
        exact_out.contains(&format!("| {ARCHIVED_ID} (archived) |")),
        "{exact_out}"
    );
    let default = run(project, home, &["recall", ARCHIVED_MARK]);
    assert!(default.status.success(), "recall: {}", describe(&default));
    assert!(
        !String::from_utf8_lossy(&default.stdout).contains(ARCHIVED_ID),
        "{}",
        String::from_utf8_lossy(&default.stdout)
    );

    // Forget the live event the ordinary way.
    std::thread::sleep(Duration::from_millis(1100)); // next autosnap ref name
    let first = run(project, home, &["forget", &live_id]);
    assert!(first.status.success(), "first forget: {}", describe(&first));
    let first_out = String::from_utf8_lossy(&first.stdout);
    assert!(first_out.starts_with("removed=true "), "{first_out}");
    commit(project, home, "forget live");

    // Forget the archived event, with a receipt.
    let receipt = home.join("archived-receipt.json");
    let second = run(
        project,
        home,
        &["forget", ARCHIVED_ID, "--proof", receipt.to_str().unwrap()],
    );
    assert!(
        second.status.success(),
        "second forget: {}",
        describe(&second)
    );
    let out = String::from_utf8_lossy(&second.stdout);
    // DMD-10: exact recall reads the archive, so clearing it is a removal.
    assert!(out.starts_with("removed=true "), "{out}");
    let cleared = out
        .lines()
        .find_map(|l| l.strip_prefix("cleared: "))
        .unwrap_or_else(|| panic!("no cleared line: {out}"));
    assert!(
        cleared.split([' ', ',']).any(|p| p == "decay_archive"),
        "{out}"
    );
    let verified = out
        .lines()
        .find_map(|l| l.strip_prefix("verified: "))
        .unwrap_or_else(|| panic!("no verified line: {out}"));
    assert!(verified.starts_with("complete_in_store "), "{out}");
    commit(project, home, "forget archived");

    // DMD-10: once forgotten, exact recall stops returning it.
    let exact = run(project, home, &["recall", ARCHIVED_MARK, "--exact"]);
    assert!(
        exact.status.success(),
        "recall --exact: {}",
        describe(&exact)
    );
    assert!(
        !String::from_utf8_lossy(&exact.stdout).contains(ARCHIVED_ID),
        "{}",
        String::from_utf8_lossy(&exact.stdout)
    );

    let text = std::fs::read_to_string(&receipt).unwrap();
    assert!(!holds(text.as_bytes(), ARCHIVED_MARK), "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["event_id"], ARCHIVED_ID);
    assert_eq!(v["removed"], true);
    let receipt_cleared: Vec<&str> = v["cleared"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert!(
        receipt_cleared.contains(&"decay_archive"),
        "{receipt_cleared:?}"
    );
    assert_eq!(v["verification"]["status"], "complete_in_store");

    // After both forgets: no marker anywhere under .agent/, and each id only
    // in the provenance ledger, which keeps the record that it existed.
    for mark in [MARK, ARCHIVED_MARK] {
        assert_eq!(
            files_holding(&agent, mark),
            Vec::<PathBuf>::new(),
            "{mark} left under .agent/"
        );
    }
    for id in [live_id.as_str(), ARCHIVED_ID] {
        let holders: Vec<PathBuf> = files_holding(&agent, id)
            .into_iter()
            .filter(|p| !p.starts_with(agent.join(".dreamd/provenance")))
            .collect();
        assert_eq!(holders, Vec::<PathBuf>::new(), "{id} left under .agent/");
    }
}

/// DMD-116: a commit that only a reflog entry reaches still holds the event.
/// `git reset --soft HEAD~1` leaves the commit made after the append reachable
/// from `HEAD`'s reflog only, and the event in the live log. The forget
/// counts that commit apart, under `git_reflog`, prints the reflog prune
/// command, and once that command runs a dry run finds no git copy.
#[test]
fn a_commit_only_a_reflog_reaches_is_counted() {
    let project = tempfile::tempdir().expect("project tempdir");
    let home = tempfile::tempdir().expect("home tempdir");
    let (project, home) = (project.path(), home.path());

    git(project, home, &["init", "-q"]);
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"forget_reflog\"\nversion = \"0.0.0\"\n",
    )
    .unwrap();
    let init = run(project, home, &["init"]);
    assert!(init.status.success(), "dreamd init: {}", describe(&init));
    commit(project, home, "init");
    let id = append(project, home);
    commit(project, home, "append");
    let held = git(project, home, &["rev-parse", "HEAD"]);
    assert_eq!(commits_holding(project, home, &id), vec![held.trim()]);

    // Move HEAD back over the commit. Nothing reaches it but the reflog.
    git(project, home, &["reset", "-q", "--soft", "HEAD~1"]);
    assert_eq!(commits_holding(project, home, &id), Vec::<String>::new());

    let receipt = home.join("receipt.json");
    let forget = run(
        project,
        home,
        &["forget", &id, "--proof", receipt.to_str().unwrap()],
    );
    assert!(forget.status.success(), "forget: {}", describe(&forget));
    let out = String::from_utf8_lossy(&forget.stdout);
    let err = String::from_utf8_lossy(&forget.stderr);
    assert!(out.starts_with("removed=true "), "{out}");
    assert!(
        out.lines()
            .any(|l| l
                == "remaining: git_reflog commits=1 paths=.agent/episodic/AGENT_LEARNINGS.jsonl"),
        "{out}"
    );
    assert!(!out.contains("remaining: git_history"), "{out}");
    assert!(
        out.lines()
            .any(|l| l.starts_with("not_checked: ") && l.contains(" git_unreachable_objects ")),
        "{out}"
    );
    assert!(err.contains("in 1 commit only a reflog reaches"), "{err}");
    assert!(
        err.contains("git reflog expire --expire=now --all && git gc --prune=now"),
        "{err}"
    );
    assert!(!err.contains("git filter-repo"), "{err}");

    let text = std::fs::read_to_string(&receipt).unwrap();
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        v["remaining"],
        serde_json::json!([{
            "place": "git_reflog",
            "commits": 1,
            "paths": [".agent/episodic/AGENT_LEARNINGS.jsonl"],
        }])
    );
    assert!(v["verification"]["not_checked"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p == "git_unreachable_objects"));

    // Run the printed command; then no git copy is left to count.
    git(
        project,
        home,
        &["reflog", "expire", "--expire=now", "--all"],
    );
    git(project, home, &["gc", "-q", "--prune=now"]);
    let dry = run(project, home, &["forget", &id, "--dry-run"]);
    assert!(dry.status.success(), "dry run: {}", describe(&dry));
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(!dry_out.contains("remaining: git_"), "{dry_out}");
}

/// DMD-110: a daemon log line that holds the forgotten id is reported under
/// `remaining` as `daemon_log`, in the output, the stderr note and the
/// receipt, and the log and its rotated copy are left byte for byte as they
/// were. dreamd never edits the log.
#[test]
fn a_daemon_log_line_holding_the_id_is_reported_and_left_in_place() {
    let project = tempfile::tempdir().expect("project tempdir");
    let home = tempfile::tempdir().expect("home tempdir");
    let (project, home) = (project.path(), home.path());
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"forget_log\"\nversion = \"0.0.0\"\n",
    )
    .unwrap();
    let init = run(project, home, &["init"]);
    assert!(init.status.success(), "dreamd init: {}", describe(&init));
    let id = append(project, home);

    // The warning a cycle writes when a lesson's exemplar is missing, and an
    // older line in the rotated copy.
    let agent = home.join(".agent");
    std::fs::create_dir_all(&agent).unwrap();
    let log = agent.join("dreamd.log");
    let rotated = agent.join("dreamd.log.1");
    let log_bytes = format!(
        "{{\"level\":\"INFO\",\"fields\":{{\"message\":\"serving\"}}}}\n\
         {{\"level\":\"WARN\",\"fields\":{{\"message\":\"lesson exemplar missing\",\"lesson_id\":\"{id}\"}}}}\n"
    );
    let rotated_bytes = format!("{{\"level\":\"WARN\",\"fields\":{{\"lesson_id\":\"{id}\"}}}}\n");
    std::fs::write(&log, &log_bytes).unwrap();
    std::fs::write(&rotated, &rotated_bytes).unwrap();

    // The dry run lists it.
    let dry = run(project, home, &["forget", &id, "--dry-run"]);
    assert!(dry.status.success(), "dry run: {}", describe(&dry));
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(
        dry_out.contains("remaining: daemon_log ~/.agent/dreamd.log lines=1\n"),
        "{dry_out}"
    );

    let receipt = project.join("receipt.json");
    let forget = run(
        project,
        home,
        &["forget", &id, "--proof", receipt.to_str().unwrap()],
    );
    assert!(forget.status.success(), "forget: {}", describe(&forget));
    let out = String::from_utf8_lossy(&forget.stdout);
    let err = String::from_utf8_lossy(&forget.stderr);
    assert!(out.starts_with("removed=true "), "{out}");
    assert!(
        out.contains(
            "remaining: daemon_log ~/.agent/dreamd.log lines=1\n\
             remaining: daemon_log ~/.agent/dreamd.log.1 lines=1\n"
        ),
        "{out}"
    );
    assert!(
        err.contains(&format!(
            "dreamd: the daemon log still holds {id} in ~/.agent/dreamd.log and ~/.agent/dreamd.log.1."
        )),
        "{err}"
    );
    assert!(err.contains("stop the daemon"), "{err}");

    let v: Value = serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
    assert_eq!(v["schema_version"], "forget-receipt/1.2");
    let logs: Vec<&Value> = v["remaining"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["place"] == "daemon_log")
        .collect();
    assert_eq!(
        logs,
        vec![
            &serde_json::json!({"place": "daemon_log", "file": "~/.agent/dreamd.log", "lines": 1}),
            &serde_json::json!({"place": "daemon_log", "file": "~/.agent/dreamd.log.1", "lines": 1}),
        ]
    );
    assert!(
        !v.to_string().contains(&home.display().to_string()),
        "the receipt names the log under ~, not the home path: {v}"
    );

    // Left in place.
    assert_eq!(std::fs::read_to_string(&log).unwrap(), log_bytes);
    assert_eq!(std::fs::read_to_string(&rotated).unwrap(), rotated_bytes);
}

/// DMD-108: a commit whose message alone names the forgotten id, as a dream
/// cycle commit's `cited:` and `pinned:` lines do, is reported under
/// `remaining` as `git_commit_message`, in the output, the stderr note and
/// the receipt, and the printed command now rewrites messages too. No commit
/// is changed.
#[test]
fn a_commit_message_naming_the_id_is_reported() {
    let project = tempfile::tempdir().expect("project tempdir");
    let home = tempfile::tempdir().expect("home tempdir");
    let (project, home) = (project.path(), home.path());

    git(project, home, &["init", "-q"]);
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"forget_message\"\nversion = \"0.0.0\"\n",
    )
    .unwrap();
    let init = run(project, home, &["init"]);
    assert!(init.status.success(), "dreamd init: {}", describe(&init));
    commit(project, home, "init");
    // The event is never committed: only the message names it.
    let id = append(project, home);
    let message = format!(
        "dreamd: cycle 2026-12-02\n\ncited: {id} {ARCHIVED_ID}\npinned: {id} {ARCHIVED_ID}"
    );
    git(
        project,
        home,
        &["commit", "-q", "--allow-empty", "-m", &message],
    );
    let named = git(project, home, &["rev-parse", "HEAD"]);
    let named = named.trim();
    assert_eq!(commits_holding(project, home, &id), Vec::<String>::new());

    let receipt = home.join("receipt.json");
    let forget = run(
        project,
        home,
        &["forget", &id, "--proof", receipt.to_str().unwrap()],
    );
    assert!(forget.status.success(), "forget: {}", describe(&forget));
    let out = String::from_utf8_lossy(&forget.stdout);
    let err = String::from_utf8_lossy(&forget.stderr);
    assert!(out.starts_with("removed=true "), "{out}");
    assert!(
        out.lines()
            .any(|l| l
                == format!("remaining: git_commit_message commits=1 first={named} last={named}")),
        "{out}"
    );
    assert!(!out.contains("remaining: git_history"), "{out}");
    assert!(!out.contains("remaining: git_reflog"), "{out}");
    assert!(!out.contains("git_commit_messages"), "{out}");
    assert!(
        err.contains(&format!("in the message of commit {}.", &named[..12])),
        "{err}"
    );
    assert!(err.contains("git filter-repo --blob-callback"), "{err}");
    assert!(err.contains("--message-callback"), "{err}");

    let text = std::fs::read_to_string(&receipt).unwrap();
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        v["remaining"],
        serde_json::json!([{
            "place": "git_commit_message",
            "commits": 1,
            "first": named,
            "last": named,
        }])
    );
    assert!(!v["verification"]["not_checked"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p == "git_commit_messages"));

    // dreamd changed no commit.
    assert_eq!(git(project, home, &["rev-parse", "HEAD"]).trim(), named);
    assert_eq!(
        git(project, home, &["log", "-1", "--format=%B"]).trim_end(),
        message
    );
}

/// DMD-79: the printed `git filter-repo` command, run exactly as printed in a
/// fresh clone, removes the event from every commit and leaves everything
/// else alone: the other events, the other cluster's lesson in every
/// `LESSONS.md` version, and a file of the user's outside `.agent/` that
/// names the id under Markdown front matter. A second `dreamd forget` then
/// reports no git history. Skipped where git-filter-repo is not installed
/// (CI installs it on Linux).
#[test]
fn the_printed_filter_repo_command_removes_the_event_from_history() {
    let probe = Command::new("git")
        .args(["filter-repo", "--version"])
        .output();
    if !probe.is_ok_and(|o| o.status.success()) {
        eprintln!("skipped: git-filter-repo is not installed");
        return;
    }
    let work = tempfile::tempdir().expect("work tempdir");
    let home = tempfile::tempdir().expect("home tempdir");
    let home = home.path();
    let project = work.path().join("project");
    let clone = work.path().join("clone");
    std::fs::create_dir(&project).unwrap();
    let project = project.as_path();

    git(project, home, &["init", "-q"]);
    std::fs::write(project.join("README.md"), "hello\n").unwrap();
    let init = run(project, home, &["init"]);
    assert!(init.status.success(), "dreamd init: {}", describe(&init));
    let config = project.join(".agent/.dreamd/config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("lesson_clusters = 2\n");
    std::fs::write(&config, text).unwrap();
    commit(project, home, "init");

    // Two clusters of three, so the cycle writes a lesson for each.
    let mut events = Vec::new();
    for (content, key) in [
        (
            format!("Staging Postgres listens on port 6543 ({MARK})"),
            "python::config::db_port",
        ),
        (
            "Staging Postgres needs sslmode=require".to_string(),
            "python::config::db_port",
        ),
        (
            "Staging Postgres user is app_rw".to_string(),
            "python::config::db_port",
        ),
        (
            "Run cargo fmt before every commit".to_string(),
            "rust::style::fmt",
        ),
        (
            "Run cargo clippy with -D warnings".to_string(),
            "rust::style::fmt",
        ),
        (
            "Keep rustfmt.toml edition at 2021".to_string(),
            "rust::style::fmt",
        ),
    ] {
        let id = append_with(project, home, &content, key);
        events.push((id, content));
    }
    // A note of the user's: Markdown front matter that starts like a
    // LESSONS.md, naming the id. The rewrite must leave it alone.
    commit(project, home, "append");
    let dream = run(project, home, &["dream", "--no-llm"]);
    assert!(dream.status.success(), "dream: {}", describe(&dream));
    commit(project, home, "dream");
    let lessons = std::fs::read_to_string(project.join(".agent/semantic/LESSONS.md")).unwrap();
    assert!(lessons.contains("rust::style::fmt"), "{lessons}");
    // The event to forget: the exemplar of the Postgres lesson.
    let tag = "<!-- dreamd:lesson id=\"";
    let (id, content) = lessons
        .split(tag)
        .skip(1)
        .filter(|rest| rest.contains("cluster=\"python::config::db_port\""))
        .find_map(|rest| events.iter().find(|(id, _)| rest.starts_with(id.as_str())))
        .cloned()
        .unwrap_or_else(|| panic!("no Postgres lesson: {lessons}"));
    let kept: Vec<String> = events
        .iter()
        .map(|(e, _)| e.clone())
        .filter(|e| *e != id)
        .collect();
    let note = format!("---\nlast_updated: 2026-12-01\n---\nThe bad memory was {id}.\n");
    std::fs::create_dir(project.join("docs")).unwrap();
    std::fs::write(project.join("docs/incident.md"), &note).unwrap();
    commit(project, home, "note");

    let forget = run(project, home, &["forget", &id]);
    assert!(forget.status.success(), "forget: {}", describe(&forget));
    commit(project, home, "forget");
    let err = String::from_utf8_lossy(&forget.stderr);
    let command = err
        .lines()
        .map(str::trim_start)
        .find(|l| l.starts_with("git filter-repo "))
        .unwrap_or_else(|| panic!("no printed command: {err}"))
        .to_string();

    // filter-repo wants a fresh clone.
    let url = format!("file://{}", project.display());
    git(
        work.path(),
        home,
        &["clone", "-q", &url, clone.to_str().unwrap()],
    );
    let mut sh = isolated(Command::new("sh"), &clone, home);
    let out = sh.args(["-c", &command]).output().expect("run sh");
    assert!(out.status.success(), "filter-repo: {}", describe(&out));

    let commits: Vec<String> = git(&clone, home, &["rev-list", "--all"])
        .lines()
        .map(str::to_string)
        .collect();
    assert!(commits.len() >= 4, "{commits:?}");
    let messages = git(&clone, home, &["log", "--all", "--format=%B"]);
    assert!(!messages.contains(&id), "{messages}");
    let mut fmt_lessons = 0;
    for c in &commits {
        let files = git(&clone, home, &["ls-tree", "-r", "--name-only", c]);
        for path in files.lines() {
            let blob = git(&clone, home, &["show", &format!("{c}:{path}")]);
            if path == "docs/incident.md" {
                assert_eq!(blob, note, "{c}:{path}");
                continue;
            }
            assert!(!blob.contains(&id), "{c}:{path} holds the id: {blob}");
            assert!(!blob.contains(&content), "{c}:{path} holds the content");
            if path == "README.md" {
                assert_eq!(blob, "hello\n");
            }
            // The init commit's log is empty; every later one holds them all.
            if path == LOG && !blob.is_empty() {
                for other in &kept {
                    assert!(blob.contains(other.as_str()), "{c}: {other} lost");
                }
            }
            if path == ".agent/semantic/LESSONS.md" && blob.contains("rust::style::fmt") {
                fmt_lessons += 1;
            }
        }
    }
    assert!(
        fmt_lessons >= 2,
        "the other lesson survives in every version"
    );

    let again = run(&clone, home, &["forget", &id]);
    let out = String::from_utf8_lossy(&again.stdout);
    assert!(!out.contains("git_history"), "{}", describe(&again));
    assert!(!out.contains("git_commit_message"), "{}", describe(&again));
}

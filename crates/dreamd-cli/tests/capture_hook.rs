//! DMD-105: the Claude Code capture hook through the real binary.
//!
//! `dreamd setup` merges one PostToolUse entry into
//! `.claude/settings.local.json` and keeps the user's other hooks; a rerun
//! leaves the file byte-identical, `--dry-run` writes nothing, and
//! `--no-capture-hook` skips it. `dreamd capture --hook claude-code` reads a
//! PostToolUse input, always exits 0 with no output, and with no daemon a
//! parallel burst of calls loses no capture.
//!
//! Every child gets `HOME` set to a tempdir, `DREAMD_LOG=off`, and a
//! `DREAMD_SOCK` no daemon binds.

#![cfg(unix)]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const SETTINGS: &str = ".claude/settings.local.json";

fn dreamd(project: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dreamd"));
    cmd.current_dir(project)
        .env("HOME", home)
        .env("DREAMD_LOG", "off")
        .env("DREAMD_SOCK", home.join("none.sock"))
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .env_remove("DREAMD_LAUNCHER")
        .env_remove("CLAUDE_PROJECT_DIR");
    cmd
}

fn project_and_home() -> (tempfile::TempDir, tempfile::TempDir) {
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join(".git")).unwrap();
    (project, tempfile::tempdir().unwrap())
}

fn setup(project: &Path, home: &Path, extra: &[&str]) -> Output {
    dreamd(project, home)
        .args([
            "setup",
            "--yes",
            "--scope",
            "project",
            "--harness",
            "claude",
        ])
        .args(extra)
        .output()
        .unwrap()
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "exit={:?}\nstdout={}\nstderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn settings(project: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(project.join(SETTINGS)).unwrap()).unwrap()
}

fn hook(project: &Path, home: &Path, input: &serde_json::Value) -> Output {
    let mut child = dreamd(project, home)
        .args(["capture", "--hook", "claude-code"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn records(project: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(project.join(".agent/captures/OBSERVATIONS.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn setup_merges_the_hook_keeps_other_hooks_and_reruns_clean() {
    let (project, home) = project_and_home();
    std::fs::create_dir(project.path().join(".claude")).unwrap();
    std::fs::write(
        project.path().join(SETTINGS),
        r#"{"hooks":{"PostToolUse":[{"matcher":"Edit","hooks":[{"type":"command","command":"fmt.sh"}]}]},"permissions":{"allow":["Bash(ls)"]}}"#,
    )
    .unwrap();

    let stdout = ok(&setup(project.path(), home.path(), &[]));
    let doc = settings(project.path());
    let post = doc["hooks"]["PostToolUse"].as_array().unwrap();
    assert_eq!(post.len(), 2, "{doc}");
    assert_eq!(post[0]["hooks"][0]["command"], "fmt.sh");
    assert_eq!(post[1]["matcher"], "Bash|Edit|MultiEdit|Write");
    assert_eq!(
        post[1]["hooks"][0],
        serde_json::json!({"type": "command", "command": "dreamd capture --hook claude-code", "async": true})
    );
    assert_eq!(doc["permissions"]["allow"][0], "Bash(ls)");
    assert!(
        stdout.contains("hook         .claude/settings.local.json  (Bash, Edit, MultiEdit, Write \u{2192} dreamd capture)\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "Remove the PostToolUse hook that runs `capture --hook claude-code` from .claude/settings.local.json."
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("Remove the /.claude/settings.local.json line from .gitignore."),
        "{stdout}"
    );
    let gitignore = std::fs::read_to_string(project.path().join(".gitignore")).unwrap();
    assert!(
        gitignore
            .lines()
            .any(|l| l == "/.claude/settings.local.json"),
        "{gitignore}"
    );

    let settings_before = std::fs::read(project.path().join(SETTINGS)).unwrap();
    let rerun = ok(&setup(project.path(), home.path(), &[]));
    assert_eq!(
        std::fs::read(project.path().join(SETTINGS)).unwrap(),
        settings_before
    );
    assert_eq!(
        std::fs::read_to_string(project.path().join(".gitignore")).unwrap(),
        gitignore
    );
    assert!(
        rerun.contains("dreamd capture)  (already there)"),
        "{rerun}"
    );
    assert!(!rerun.contains("Remove the PostToolUse hook"), "{rerun}");
}

#[test]
fn npx_launcher_writes_the_npx_command() {
    let (project, home) = project_and_home();
    let out = dreamd(project.path(), home.path())
        .env("DREAMD_LAUNCHER", "npx")
        .args([
            "setup",
            "--yes",
            "--scope",
            "project",
            "--harness",
            "claude",
        ])
        .output()
        .unwrap();
    ok(&out);
    assert_eq!(
        settings(project.path())["hooks"]["PostToolUse"][0]["hooks"][0]["command"],
        "npx -y dreamd-mcp capture --hook claude-code"
    );
}

#[test]
fn dry_run_and_opt_out_write_no_hook() {
    let (project, home) = project_and_home();
    let stdout = ok(&setup(project.path(), home.path(), &["--dry-run"]));
    assert!(
        stdout.contains("dry-run: would add the dreamd capture hook (PostToolUse) to .claude/settings.local.json"),
        "{stdout}"
    );
    assert!(!project.path().join(".claude").exists());
    assert!(!project.path().join(".gitignore").exists());

    let stdout = ok(&setup(project.path(), home.path(), &["--no-capture-hook"]));
    assert!(!project.path().join(SETTINGS).exists());
    assert!(!stdout.contains("hook "), "{stdout}");
}

#[test]
fn malformed_settings_skips_the_hook_and_setup_finishes() {
    let (project, home) = project_and_home();
    std::fs::create_dir(project.path().join(".claude")).unwrap();
    std::fs::write(project.path().join(SETTINGS), "{ nope").unwrap();
    let out = setup(project.path(), home.path(), &[]);
    ok(&out);
    assert_eq!(
        std::fs::read_to_string(project.path().join(SETTINGS)).unwrap(),
        "{ nope"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("capture hook: skipped"), "{stderr}");
}

#[test]
fn hook_captures_bash_and_edit_and_prints_nothing() {
    let (project, home) = project_and_home();
    ok(&dreamd(project.path(), home.path())
        .arg("init")
        .output()
        .unwrap());
    let cwd = project.path().to_str().unwrap();

    let bash = hook(
        project.path(),
        home.path(),
        &serde_json::json!({
            "hook_event_name": "PostToolUse", "cwd": cwd, "tool_name": "Bash",
            "tool_input": {"command": "cargo test"},
            "tool_response": {"stdout": "test result: ok. 3 passed\n", "stderr": ""}
        }),
    );
    let edit = hook(
        project.path(),
        home.path(),
        &serde_json::json!({
            "hook_event_name": "PostToolUse", "cwd": cwd, "tool_name": "Edit",
            "tool_input": {"file_path": format!("{cwd}/src/lib.rs"), "old_string": "a", "new_string": "b"},
            "tool_response": {"filePath": format!("{cwd}/src/lib.rs")}
        }),
    );
    let read = hook(
        project.path(),
        home.path(),
        &serde_json::json!({"cwd": cwd, "tool_name": "Read", "tool_input": {}, "tool_response": "x"}),
    );
    for out in [&bash, &edit, &read] {
        assert_eq!(out.status.code(), Some(0));
        assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
    }
    let recs = records(project.path());
    assert_eq!(recs.len(), 2, "{recs:?}");
    assert_eq!(recs[0]["kind"], "tool_output");
    assert_eq!(recs[0]["label"], "$ cargo test");
    assert_eq!(recs[0]["source_harness"], "claude-code");
    assert_eq!(recs[1]["kind"], "diff");
    assert_eq!(recs[1]["label"], "Edit src/lib.rs");
}

#[test]
fn bad_input_exits_zero_and_is_logged() {
    let (project, home) = project_and_home();
    ok(&dreamd(project.path(), home.path())
        .arg("init")
        .output()
        .unwrap());
    let child = dreamd(project.path(), home.path())
        .args(["capture", "--hook", "claude-code"])
        .stdin(Stdio::piped())
        .output_with(b"not json");
    assert_eq!(child.status.code(), Some(0));
    assert!(child.stdout.is_empty() && child.stderr.is_empty());
    let log = std::fs::read_to_string(project.path().join(".agent/captures/hook.log")).unwrap();
    assert!(log.contains("hook input is not JSON"), "{log}");

    // No store at all: nothing to write to, still exit 0.
    let bare = tempfile::tempdir().unwrap();
    let out = dreamd(bare.path(), home.path())
        .args(["capture", "--hook", "claude-code"])
        .stdin(Stdio::piped())
        .output_with(b"{}");
    assert_eq!(out.status.code(), Some(0));
    assert!(!bare.path().join(".agent").exists());
}

/// Acceptance: with no daemon, a burst of parallel tool calls loses no
/// capture. Every call is a separate process, as Claude Code runs them.
#[test]
fn parallel_burst_with_no_daemon_loses_nothing() {
    let (project, home) = project_and_home();
    ok(&dreamd(project.path(), home.path())
        .arg("init")
        .output()
        .unwrap());
    let cwd = project.path().to_str().unwrap().to_string();
    const N: usize = 24;
    let children: Vec<_> = (0..N)
        .map(|i| {
            let mut child = dreamd(project.path(), home.path())
                .args(["capture", "--hook", "claude-code"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let input = serde_json::json!({
                "cwd": cwd, "tool_name": "Bash",
                "tool_input": {"command": format!("echo {i}")},
                "tool_response": {"stdout": format!("burst output {i}\n"), "stderr": ""}
            });
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.to_string().as_bytes())
                .unwrap();
            child
        })
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    let recs = records(project.path());
    assert_eq!(recs.len(), N, "every capture lands");
    let mut labels: Vec<String> = recs
        .iter()
        .map(|r| r["label"].as_str().unwrap().to_string())
        .collect();
    labels.sort();
    labels.dedup();
    assert_eq!(labels.len(), N);
    assert!(!project.path().join(".agent/captures/hook.log").exists());
}

trait OutputWith {
    fn output_with(&mut self, stdin: &[u8]) -> Output;
}

impl OutputWith for Command {
    fn output_with(&mut self, stdin: &[u8]) -> Output {
        let mut child = self
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        child.wait_with_output().unwrap()
    }
}

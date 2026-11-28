//! DMD-88: what `dreamd doctor` and recovery say when `state.json` or
//! `config.toml` does not parse.
//!
//! Each test scaffolds a real store with `git init` and `dreamd init`, under
//! its own `HOME` and `XDG_CONFIG_HOME`, so no runner config or daemon is
//! read.

use std::path::Path;
use std::process::{Command, Output};

fn dreamd_bin() -> &'static str {
    env!("CARGO_BIN_EXE_dreamd")
}

fn dreamd(project: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(dreamd_bin())
        .args(args)
        .current_dir(project)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env_remove("DREAMD_SOCK")
        .env_remove("DREAMD_LAUNCHER")
        .output()
        .expect("run dreamd")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A scaffolded, registered store with one learning in its log.
fn store() -> (tempfile::TempDir, tempfile::TempDir) {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(project.path())
        .status()
        .expect("git init");
    assert!(git.success());
    let init = dreamd(project.path(), home.path(), &["init"]);
    assert!(init.status.success(), "init: {}", stderr(&init));
    let line = concat!(
        "{\"schema_version\":\"1.0.0\",\"id\":\"evt_01ARZ3NDEKTSV4RRFFQ69G5FAV\",",
        "\"timestamp\":\"2026-01-01T00:00:00Z\",\"pain\":5.0,\"importance\":6.0,",
        "\"pinned\":false,\"skill_action\":\"rust::eh\",\"source_harness\":\"test\",",
        "\"content\":\"axum handlers need IntoResponse\"}\n"
    );
    std::fs::write(
        project.path().join(".agent/episodic/AGENT_LEARNINGS.jsonl"),
        line,
    )
    .unwrap();
    (project, home)
}

/// T131-05: a corrupt state.json, with no WAL on disk, is named as
/// state.json by the writer that trips on it and by doctor, and
/// `doctor --repair` resets it instead of refusing.
#[test]
fn a_corrupt_state_json_is_named_and_repair_resets_it() {
    let (project, home) = store();
    let state = project.path().join(".agent/.dreamd/state.json");
    std::fs::write(&state, b"{1: 2}").unwrap();
    assert!(!project
        .path()
        .join(".agent/.dreamd/dream_in_progress.wal")
        .exists());

    // A cycle takes the writer lock, which reads state.json.
    let dream = dreamd(project.path(), home.path(), &["dream", "--no-commit"]);
    assert!(!dream.status.success(), "stdout: {}", stdout(&dream));
    let said = format!("{}{}", stdout(&dream), stderr(&dream));
    assert!(said.contains("state.json is not valid"), "{said}");
    assert!(said.contains("dreamd doctor --repair"), "{said}");
    assert!(!said.contains("WAL parse"), "no WAL exists: {said}");

    let doctor = dreamd(project.path(), home.path(), &["doctor"]);
    assert_eq!(doctor.status.code(), Some(1), "{}", stdout(&doctor));
    assert!(
        stdout(&doctor)
            .lines()
            .any(|l| l.starts_with("state_json: not valid (")),
        "{}",
        stdout(&doctor)
    );

    let repair = dreamd(project.path(), home.path(), &["doctor", "--repair"]);
    let repaired = stdout(&repair);
    assert!(
        repaired.contains("repair: moved the unparseable state.json to "),
        "stdout: {repaired}\nstderr: {}",
        stderr(&repair)
    );
    assert!(!stderr(&repair).contains("refused"), "{}", stderr(&repair));
    let sidecars: Vec<_> = std::fs::read_dir(project.path().join(".agent/.dreamd"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("state.json.corrupt-")
        })
        .collect();
    assert_eq!(sidecars.len(), 1, "the old bytes are kept beside it");

    let after = dreamd(project.path(), home.path(), &["doctor"]);
    assert!(
        stdout(&after).lines().any(|l| l == "state_json: ok"),
        "{}",
        stdout(&after)
    );
    let dream = dreamd(project.path(), home.path(), &["dream", "--no-commit"]);
    assert!(
        dream.status.success(),
        "a cycle runs again: {}",
        stderr(&dream)
    );
}

/// T131-09: a project config.toml that does not parse is one line, and
/// doctor still runs its other checks.
#[test]
fn a_broken_config_is_one_line_and_the_other_checks_run() {
    let (project, home) = store();
    std::fs::write(
        project.path().join(".agent/.dreamd/config.toml"),
        "redaction = \"maybe\"\n[[[\n",
    )
    .unwrap();

    let doctor = dreamd(project.path(), home.path(), &["doctor"]);
    let out = stdout(&doctor);
    assert_eq!(doctor.status.code(), Some(1), "{out}");
    let config_lines: Vec<&str> = out.lines().filter(|l| l.starts_with("config: ")).collect();
    assert_eq!(config_lines.len(), 1, "{out}");
    assert!(
        config_lines[0].contains("config parse error"),
        "{}",
        config_lines[0]
    );
    for check in ["dream_cycle_wal: ok", "state_json: ok"] {
        assert!(out.lines().any(|l| l == check), "missing {check:?}:\n{out}");
    }
}

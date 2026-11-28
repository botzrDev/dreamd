//! A reader that goes away is not an error (DMD-96, T131-15).
//!
//! `dreamd status | head -1` closes the pipe after one line, and the next write
//! fails with `EPIPE`. Each command here runs with stdout on a pipe whose read
//! end is already closed, so its first write hits `EPIPE` at once. It must
//! say nothing about the pipe and exit with the code it has when its output is
//! read (`status` exits 1 when no daemon runs, by design). With stderr on the
//! same closed pipe (`2>&1 | head -1`), nothing may panic.

#![cfg(unix)]

use std::io::{PipeWriter, Read};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

/// `cmd` in `project`, with the test's environment rules for dreamd and git.
fn isolated(mut cmd: Command, project: &Path, home: &Path) -> Command {
    cmd.current_dir(project)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("DREAMD_LOG", "off")
        .env_remove("DREAMD_SOCK")
        .env_remove("DREAMD_LAUNCHER")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd
}

/// A pipe whose read end is closed: every write to it fails with `EPIPE`.
fn closed_pipe() -> PipeWriter {
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    writer
}

/// A fresh git project with an initialised store, and its own HOME.
fn store() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let git = isolated(Command::new("git"), &project, &home)
        .args(["init", "-q"])
        .status()
        .expect("git init");
    assert!(git.success());
    let init = isolated(Command::new(env!("CARGO_BIN_EXE_dreamd")), &project, &home)
        .arg("init")
        .output()
        .expect("dreamd init");
    assert!(
        init.status.success(),
        "dreamd init: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    (tmp, project, home)
}

/// The exit code of `dreamd args` when its output is read.
fn read_normally(project: &Path, home: &Path, args: &[&str]) -> Option<i32> {
    isolated(Command::new(env!("CARGO_BIN_EXE_dreamd")), project, home)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("run dreamd {args:?}: {e}"))
        .status
        .code()
}

/// Run `dreamd args` with stdout on a closed pipe and stderr captured.
fn stdout_closed(project: &Path, home: &Path, args: &[&str]) -> (ExitStatus, String) {
    let mut child = isolated(Command::new(env!("CARGO_BIN_EXE_dreamd")), project, home)
        .args(args)
        .stdin(Stdio::null())
        .stdout(closed_pipe())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn dreamd {args:?}: {e}"));
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    (child.wait().unwrap(), stderr)
}

/// Run `dreamd args` with stdout and stderr on the same closed pipe.
fn both_closed(project: &Path, home: &Path, args: &[&str]) -> ExitStatus {
    let writer = closed_pipe();
    let stderr = writer.try_clone().unwrap();
    isolated(Command::new(env!("CARGO_BIN_EXE_dreamd")), project, home)
        .args(args)
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(stderr)
        .status()
        .unwrap_or_else(|e| panic!("run dreamd {args:?}: {e}"))
}

const COMMANDS: &[&[&str]] = &[
    &["version"],
    &["--version"],
    &["status"],
    &["score"],
    &["recall", "anything"],
    &["doctor"],
    &["blame", "anything"],
];

#[test]
fn a_closed_stdout_changes_neither_the_exit_code_nor_stderr() {
    let (_tmp, project, home) = store();
    for args in COMMANDS {
        let expected = read_normally(&project, &home, args);
        let (status, stderr) = stdout_closed(&project, &home, args);
        assert_eq!(
            status.code(),
            expected,
            "dreamd {args:?} with stdout closed: {status:?}, stderr {stderr:?}"
        );
        assert!(
            !stderr.contains("Broken pipe") && !stderr.contains("panicked"),
            "dreamd {args:?} reported the closed pipe: {stderr:?}"
        );
    }
}

#[test]
fn closed_stdout_and_stderr_do_not_panic() {
    let (_tmp, project, home) = store();
    for args in COMMANDS {
        let expected = read_normally(&project, &home, args);
        let status = both_closed(&project, &home, args);
        assert_ne!(
            status.code(),
            Some(101),
            "dreamd {args:?} panicked with stdout and stderr closed"
        );
        assert!(
            status.code() == expected || status.code() == Some(0),
            "dreamd {args:?}: {status:?}, read normally {expected:?}"
        );
    }
}

//! DMD-159: `dreamd undo-cycle <commit>` takes back one dream cycle when the
//! log has grown since, where `git revert` of the cycle commit conflicts on
//! the append-only log.
//!
//! Subprocess tests in the shape of `dream_autobiography.rs`: raw
//! `std::process::Command` + `CARGO_BIN_EXE_dreamd`, `HOME` a tempdir,
//! `DREAMD_LOG=off`, no `DREAMD_SOCK` (so `dream` runs in process and the
//! daemon is not running) and no `SOURCE_DATE_EPOCH`. The repo is built and
//! read with git2. Unix-only: the in-process cycle takes the writer lock.
//!
//! Each test builds the same history: three `rust::borrow` events and a first
//! cycle (one lesson), an old event the user commits, then four
//! `shell::search` events and a second cycle that replaces the lesson and
//! archives the old event. That second cycle is the one taken back.
#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Output};

const LOG: &str = ".agent/episodic/AGENT_LEARNINGS.jsonl";
const LESSONS: &str = ".agent/semantic/LESSONS.md";
const UNDOS: &str = ".agent/.dreamd/provenance/undos.jsonl";

const OLD: &str = "evt_01ARZ3NDEKTSV4RRFFQ69G5FA6";
const AFTER: &str = "evt_01ARZ3NDEKTSV4RRFFQ69G5FA7";
const SEARCH: [&str; 4] = [
    "evt_01ARZ3NDEKTSV4RRFFQ69G5FA4",
    "evt_01ARZ3NDEKTSV4RRFFQ69G5FA5",
    "evt_01ARZ3NDEKTSV4RRFFQ69G5FA8",
    "evt_01ARZ3NDEKTSV4RRFFQ69G5FA9",
];

struct Project {
    dir: tempfile::TempDir,
    home: tempfile::TempDir,
}

impl Project {
    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.dir.path().join(rel)
    }

    fn repo(&self) -> git2::Repository {
        git2::Repository::open(self.dir.path()).unwrap()
    }

    fn head(&self) -> git2::Oid {
        self.repo().head().unwrap().peel_to_commit().unwrap().id()
    }

    fn message(&self, oid: git2::Oid) -> String {
        let repo = self.repo();
        let commit = repo.find_commit(oid).unwrap();
        String::from_utf8_lossy(commit.message_bytes()).into_owned()
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path(rel)).unwrap()
    }

    /// `rel` as committed in `rev`.
    fn blob(&self, rev: &str, rel: &str) -> String {
        let repo = self.repo();
        let tree = repo.revparse_single(rev).unwrap().peel_to_tree().unwrap();
        let entry = tree.get_path(Path::new(rel)).unwrap();
        let blob = repo.find_blob(entry.id()).unwrap();
        String::from_utf8(blob.content().to_vec()).unwrap()
    }

    /// Ids of the log's records, in order.
    fn log_ids(&self) -> Vec<String> {
        self.read(LOG).lines().map(|l| field(l, "id")).collect()
    }

    fn pinned(&self, id: &str) -> bool {
        let line = self
            .read(LOG)
            .lines()
            .find(|l| field(l, "id") == id)
            .unwrap_or_else(|| panic!("{id} not in the log"))
            .to_string();
        serde_json::from_str::<serde_json::Value>(&line).unwrap()["pinned"]
            .as_bool()
            .unwrap_or(false)
    }
}

fn field(line: &str, key: &str) -> String {
    serde_json::from_str::<serde_json::Value>(line).unwrap()[key]
        .as_str()
        .unwrap()
        .to_string()
}

fn dreamd(project: &Project, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dreamd"))
        .args(args)
        .current_dir(project.dir.path())
        .env("HOME", project.home.path())
        .env("DREAMD_LOG", "off")
        .env_remove("DREAMD_SOCK")
        .env_remove("SOURCE_DATE_EPOCH")
        .output()
        .unwrap_or_else(|e| panic!("run dreamd {args:?}: {e}"))
}

fn text(out: &Output) -> String {
    format!(
        "exit={:?}\nstdout={}\nstderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn stdout_ok(project: &Project, args: &[&str]) -> String {
    let out = dreamd(project, args);
    assert!(out.status.success(), "dreamd {args:?} {}", text(&out));
    String::from_utf8(out.stdout).unwrap()
}

/// One timestamp for every record that names none. With the clock read per
/// record, a run that crossed a second boundary between appends gave later
/// events a newer time and so a higher salience, and the cycle pinned one of
/// them instead of `SEARCH[0]` (seen on a slow macOS runner).
fn default_timestamp() -> &'static str {
    static NOW: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NOW.get_or_init(|| chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

fn record(id: &str, skill: &str, pain: f64, timestamp: Option<&str>, content: &str) -> String {
    let now = default_timestamp();
    let mut line = serde_json::json!({
        "schema_version": "1.0.0",
        "id": id,
        "timestamp": timestamp.unwrap_or(now),
        "pain": pain,
        "importance": 8.0,
        "skill_action": skill,
        "source_harness": "claude-code",
        "content": content,
    })
    .to_string();
    line.push('\n');
    line
}

fn append(project: &Project, line: &str) {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(project.path(LOG))
        .unwrap()
        .write_all(line.as_bytes())
        .unwrap();
}

fn user_commit(repo: &git2::Repository, paths: &[&str], msg: &str) -> git2::Oid {
    let mut index = repo.index().unwrap();
    // dreamd commits through its own handle; reread what it wrote.
    index.read(true).unwrap();
    for p in paths {
        index.add_path(Path::new(p)).unwrap();
    }
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let parent = repo.head().ok().map(|h| h.peel_to_commit().unwrap());
    let parents: Vec<&git2::Commit<'_>> = parent.iter().collect();
    let sig = git2::Signature::now("user", "user@example.com").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, &parents)
        .unwrap()
}

/// The history in the module doc. Returns the project and the second cycle's
/// commit.
fn two_cycles() -> (Project, git2::Oid) {
    let project = Project {
        dir: tempfile::tempdir().unwrap(),
        home: tempfile::tempdir().unwrap(),
    };
    let repo = git2::Repository::init(project.dir.path()).unwrap();
    std::fs::write(project.path("README"), b"readme\n").unwrap();
    user_commit(&repo, &["README"], "readme");
    stdout_ok(&project, &["init"]);

    for (n, id) in [
        "evt_01ARZ3NDEKTSV4RRFFQ69G5FA1",
        "evt_01ARZ3NDEKTSV4RRFFQ69G5FA2",
        "evt_01ARZ3NDEKTSV4RRFFQ69G5FA3",
    ]
    .iter()
    .enumerate()
    {
        append(
            &project,
            &record(id, "rust::borrow", 6.0, None, &format!("clone the vec {n}")),
        );
    }
    stdout_ok(&project, &["dream", "--no-llm"]);

    append(
        &project,
        &record(
            OLD,
            "misc::old",
            6.0,
            Some("2026-01-01T00:00:00Z"),
            "old one",
        ),
    );
    user_commit(&repo, &[LOG], "user: log");

    for (n, id) in SEARCH.iter().enumerate() {
        append(
            &project,
            &record(
                id,
                "shell::search",
                9.0,
                None,
                &format!("use rg not grep {n}"),
            ),
        );
    }
    stdout_ok(&project, &["dream", "--no-llm"]);
    let cycle = project.head();
    let msg = project.message(cycle);
    assert!(
        msg.starts_with("dreamd: cycle "),
        "second cycle committed: {msg}"
    );
    assert!(
        !project.log_ids().iter().any(|id| id == OLD),
        "the second cycle archives the old event"
    );
    assert!(
        project.pinned(SEARCH[0]),
        "the second cycle pins its exemplar"
    );
    (project, cycle)
}

/// The bug: an event appended after the cycle, daemon stopped, nothing
/// committed or stashed. The undo restores the lesson and the archived event,
/// keeps the new event, unpins what the cycle pinned, commits, and records it.
#[test]
fn undo_keeps_events_appended_after_the_cycle() {
    let (project, cycle) = two_cycles();
    let cycle_hex = cycle.to_string();
    append(
        &project,
        &record(
            AFTER,
            "rust::borrow",
            6.0,
            None,
            "new learning after the cycle",
        ),
    );
    let before_undo = project.read(LOG);

    let dry = stdout_ok(&project, &["undo-cycle", "--dry-run", &cycle_hex]);
    assert!(dry.starts_with("would_undo="), "{dry}");
    assert_eq!(project.read(LOG), before_undo, "a dry run writes nothing");

    let out = stdout_ok(&project, &["undo-cycle", &cycle_hex]);
    assert!(out.contains("lessons=restored"), "{out}");
    assert!(out.contains(&format!("restored: {OLD}")), "{out}");

    assert_eq!(
        project.read(LESSONS),
        project.blob(&format!("{cycle_hex}~1"), LESSONS),
        "LESSONS.md is back to what it was before the cycle"
    );
    let ids = project.log_ids();
    assert!(ids.iter().any(|id| id == OLD), "the archived event is back");
    assert!(ids.iter().any(|id| id == AFTER), "the later event is kept");
    assert_eq!(ids.last().map(String::as_str), Some(AFTER), "order kept");
    for id in SEARCH {
        assert!(ids.iter().any(|i| i == id), "{id} kept");
    }
    assert!(!project.pinned(SEARCH[0]), "the cycle's pin is taken back");
    let lines = project.read(LOG);
    assert!(!lines.contains("<<<<<<<"), "no conflict markers");

    let message = project.message(project.head());
    assert!(message.starts_with("dreamd: undo cycle "), "{message}");
    assert!(
        message.contains(&format!("undoes: {cycle_hex}")),
        "{message}"
    );

    let undos = project.read(UNDOS);
    assert_eq!(undos.lines().count(), 1, "{undos}");
    assert!(undos.contains(&cycle_hex), "{undos}");

    let again = stdout_ok(&project, &["undo-cycle", &cycle_hex]);
    assert!(
        again.contains("undone=none lessons=already_undone"),
        "{again}"
    );
    assert_eq!(
        project.read(UNDOS).lines().count(),
        1,
        "a no-op adds no record"
    );
}

/// After a forget, the undo leaves the forgotten event out and the log has no
/// conflict, where `git revert` would conflict on the rewritten log.
#[test]
fn undo_after_a_forget_leaves_the_forgotten_event_out() {
    let (project, cycle) = two_cycles();
    let cycle_hex = cycle.to_string();
    append(
        &project,
        &record(
            AFTER,
            "rust::borrow",
            6.0,
            None,
            "new learning after the cycle",
        ),
    );
    let forget = dreamd(&project, &["forget", SEARCH[1]]);
    assert!(forget.status.success(), "forget {}", text(&forget));

    let out = stdout_ok(&project, &["undo-cycle", &cycle_hex]);
    assert!(out.contains("lessons=restored"), "{out}");
    let ids = project.log_ids();
    assert!(
        !ids.iter().any(|id| id == SEARCH[1]),
        "the forgotten event stays out"
    );
    assert!(ids.iter().any(|id| id == OLD), "the archived event is back");
    assert!(ids.iter().any(|id| id == AFTER), "the later event is kept");
    assert!(
        !project.read(LOG).contains("<<<<<<<"),
        "no conflict markers"
    );
    assert!(project.read(UNDOS).contains(&cycle_hex));
}

/// A later cycle changed LESSONS.md: the undo refuses, names the later cycle,
/// and changes nothing.
#[test]
fn undo_refuses_when_a_later_cycle_changed_the_lessons() {
    let (project, cycle) = two_cycles();
    for (n, id) in [
        "evt_01ARZ3NDEKTSV4RRFFQ69G5FAA",
        "evt_01ARZ3NDEKTSV4RRFFQ69G5FAB",
        "evt_01ARZ3NDEKTSV4RRFFQ69G5FAC",
        "evt_01ARZ3NDEKTSV4RRFFQ69G5FAD",
        "evt_01ARZ3NDEKTSV4RRFFQ69G5FAE",
    ]
    .iter()
    .enumerate()
    {
        append(
            &project,
            &record(
                id,
                "docker::cache",
                10.0,
                None,
                &format!("order layers {n}"),
            ),
        );
    }
    stdout_ok(&project, &["dream", "--no-llm"]);
    let later = project.head();
    assert_ne!(later, cycle);
    assert_ne!(
        project.blob(&later.to_string(), LESSONS),
        project.blob(&cycle.to_string(), LESSONS),
        "the later cycle changed LESSONS.md"
    );
    let log = project.read(LOG);
    let lessons = project.read(LESSONS);

    let out = dreamd(&project, &["undo-cycle", &cycle.to_string()]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("later dream cycles rewrote it"), "{stderr}");
    let later_short = &later.to_string()[..7];
    assert!(
        stderr.contains(later_short),
        "names the later cycle: {stderr}"
    );
    assert!(stderr.contains("Nothing was changed"), "{stderr}");
    assert_eq!(project.read(LOG), log);
    assert_eq!(project.read(LESSONS), lessons);
    assert_eq!(project.head(), later, "no commit");
    assert!(!project.path(UNDOS).exists(), "no record");
}

/// A commit that is not a dream cycle is refused.
#[test]
fn undo_refuses_a_commit_that_is_not_a_cycle() {
    let (project, _) = two_cycles();
    let readme = project.repo().revparse_single("HEAD~3").unwrap().id();
    let out = dreamd(&project, &["undo-cycle", &readme.to_string()]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("is not a dream cycle commit"), "{stderr}");
}

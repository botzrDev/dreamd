//! DMD-101: `dreamd capture` through the real binary. Stdin is stored as a
//! blob named by its SHA-256 plus one observation record; exact recall finds
//! a detail deep in it, names the chunk's lines and reads VERBATIM, then
//! REPORTED once the blob is gone; parallel captures all land with no
//! daemon, and go through a live one; `forget` removes a capture.
//!
//! Every child gets `HOME` set to a tempdir and `DREAMD_LOG=off`. Captures
//! that must not reach a daemon point `DREAMD_SOCK` at a path no daemon
//! binds. Helpers are copied from `watch_sock.rs` (test files share no
//! helpers).

#![cfg(unix)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(30);
const DETAIL: &str = "zebrafinchquartz99";

struct Store {
    project: tempfile::TempDir,
    home: tempfile::TempDir,
}

impl Store {
    fn project(&self) -> &Path {
        self.project.path()
    }

    /// A socket path no daemon binds.
    fn no_daemon(&self) -> PathBuf {
        self.home.path().join("none.sock")
    }

    fn captures(&self) -> PathBuf {
        self.project().join(".agent/captures")
    }

    fn records(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.captures().join("OBSERVATIONS.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn blob(&self, sha: &str) -> PathBuf {
        self.captures()
            .join("blobs/sha256")
            .join(&sha[..2])
            .join(&sha[2..])
    }
}

fn dreamd(project: &Path, home: &Path, sock: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dreamd"));
    cmd.current_dir(project)
        .env("HOME", home)
        .env("DREAMD_LOG", "off")
        .env("DREAMD_SOCK", sock)
        .env_remove("DREAMD_LAUNCHER");
    cmd
}

fn describe(out: &Output) -> String {
    format!(
        "exit={:?}\nstdout={}\nstderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn seed() -> Store {
    let store = Store {
        project: tempfile::tempdir().unwrap(),
        home: tempfile::tempdir().unwrap(),
    };
    std::fs::create_dir(store.project().join(".git")).unwrap();
    let out = run(&store, &store.no_daemon(), &["init", "--quiet"]);
    assert!(out.status.success(), "init: {}", describe(&out));
    store
}

fn run(store: &Store, sock: &Path, args: &[&str]) -> Output {
    dreamd(store.project(), store.home.path(), sock)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn spawn_capture(store: &Store, sock: &Path, args: &[&str], input: &[u8]) -> Child {
    let mut child = dreamd(store.project(), store.home.path(), sock)
        .arg("capture")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input).unwrap();
    drop(stdin);
    child
}

/// `dreamd capture` with `input`; returns (id, sha256, via).
fn capture(store: &Store, sock: &Path, args: &[&str], input: &[u8]) -> (String, String, String) {
    let out = spawn_capture(store, sock, args, input)
        .wait_with_output()
        .unwrap();
    assert!(out.status.success(), "capture: {}", describe(&out));
    parse_captured(&String::from_utf8_lossy(&out.stdout))
}

fn parse_captured(stdout: &str) -> (String, String, String) {
    let line = stdout.lines().next().unwrap_or_default();
    let words: Vec<&str> = line.split(' ').collect();
    assert_eq!(words[0], "captured", "{stdout}");
    let field = |k: &str| {
        words
            .iter()
            .find_map(|w| w.strip_prefix(&format!("{k}=")))
            .unwrap_or_else(|| panic!("no {k}= in {stdout}"))
            .to_string()
    };
    (words[1].to_string(), field("sha256"), field("via"))
}

/// About 30 KB of output with [`DETAIL`] on line 205, about 20 KB in.
fn long_output() -> String {
    let mut out = String::new();
    for i in 1..=300 {
        if i == 205 {
            out.push_str(&format!(
                "error[E0599]: {DETAIL} not found in scope (line {i})\n"
            ));
        } else {
            out.push_str(&format!(
                "   Compiling crate-{i:03} v0.1.0 (/work/crates/crate-{i:03}) and some padding text\n"
            ));
        }
    }
    out
}

/// The `[#n] <id> <TIER> blob <sha>:<s>-<e>` line for `id`, as (tier, s, e).
fn source_line(stdout: &str, id: &str) -> Option<(String, usize, usize)> {
    stdout.lines().find_map(|l| {
        let rest = l.split_once("] ")?.1;
        let mut words = rest.split(' ');
        if words.next()? != id {
            return None;
        }
        let tier = words.next()?.to_string();
        assert_eq!(words.next()?, "blob", "{l}");
        let lines = words.next()?.split_once(':')?.1;
        let (s, e) = lines.split_once('-')?;
        Some((tier, s.parse().ok()?, e.parse().ok()?))
    })
}

#[test]
fn a_capture_is_found_deep_in_and_reads_verbatim_then_reported() {
    let store = seed();
    let none = store.no_daemon();
    let text = long_output();
    let (id, sha, via) = capture(
        &store,
        &none,
        &["--label", "pelicanlabel77 run"],
        text.as_bytes(),
    );
    assert_eq!(via, "local");
    assert!(id.starts_with("obs_"), "{id}");
    assert_eq!(std::fs::read(store.blob(&sha)).unwrap(), text.as_bytes());

    // The same bytes again: a second record, the same one blob.
    let (id2, sha2, _) = capture(&store, &none, &[], text.as_bytes());
    assert_ne!(id, id2);
    assert_eq!(sha, sha2);
    let blobs = std::fs::read_dir(store.blob(&sha).parent().unwrap())
        .unwrap()
        .count();
    assert_eq!(blobs, 1);
    assert_eq!(store.records().len(), 2);

    // Exact recall finds the detail 20 KB in, and the hit names its chunk.
    let out = run(&store, &none, &["recall", "--exact", DETAIL]);
    assert!(out.status.success(), "{}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (tier, s, e) = source_line(&stdout, &id).unwrap_or_else(|| panic!("{stdout}"));
    assert_eq!(tier, "VERBATIM", "{stdout}");
    assert!(s <= 205 && 205 <= e, "{s}-{e}: {stdout}");
    assert!(stdout.contains("| VERBATIM |"), "{stdout}");

    // Default recall never returns an observation.
    let out = run(&store, &none, &["recall", DETAIL]);
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("obs_"),
        "{}",
        describe(&out)
    );

    // The blob is gone: found by its label, REPORTED.
    std::fs::remove_file(store.blob(&sha)).unwrap();
    let out = run(&store, &none, &["recall", "--exact", "pelicanlabel77"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&id), "{}", describe(&out));
    assert!(stdout.contains("| REPORTED |"), "{stdout}");
    assert!(!stdout.contains("VERBATIM"), "{stdout}");
}

#[test]
fn twenty_parallel_captures_with_no_daemon_all_land() {
    let store = seed();
    let none = store.no_daemon();
    let children: Vec<Child> = (0..20)
        .map(|i| {
            spawn_capture(
                &store,
                &none,
                &[],
                format!("parallel output {i}\n").as_bytes(),
            )
        })
        .collect();
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", describe(&out));
        assert!(String::from_utf8_lossy(&out.stdout).contains("via=local"));
    }
    assert_eq!(store.records().len(), 20);
    let mut shas: Vec<String> = store
        .records()
        .iter()
        .map(|r| r["sha256"].as_str().unwrap().to_string())
        .collect();
    shas.sort();
    shas.dedup();
    assert_eq!(shas.len(), 20);
    for sha in shas {
        assert!(store.blob(&sha).is_file());
    }
}

#[test]
fn forget_removes_a_capture_and_its_blob() {
    let store = seed();
    let none = store.no_daemon();
    let (id, sha, _) = capture(&store, &none, &[], format!("{DETAIL} once\n").as_bytes());

    let out = run(&store, &none, &["forget", "--dry-run", &id]);
    assert!(out.status.success(), "{}", describe(&out));
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("would_remove=true blob=deleted\n"));
    assert!(store.blob(&sha).is_file());

    let out = run(&store, &none, &["forget", &id]);
    assert!(out.status.success(), "{}", describe(&out));
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("removed=true blob=deleted\n"));
    assert!(!store.blob(&sha).exists());
    assert!(store.records().is_empty());

    let out = run(&store, &none, &["recall", "--exact", DETAIL]);
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains(&id),
        "{}",
        describe(&out)
    );

    let out = run(&store, &none, &["forget", &id]);
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("removed=false\n"));

    let out = run(&store, &none, &["forget", "obs_nope"]);
    assert_eq!(out.status.code(), Some(2), "{}", describe(&out));
}

#[test]
fn capture_refuses_bytes_that_are_not_text_and_redacts_secrets() {
    let store = seed();
    let none = store.no_daemon();
    let out = spawn_capture(&store, &none, &[], &[0xff, 0xfe, 0x00, b'\n'])
        .wait_with_output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not valid UTF-8"));
    assert!(store.records().is_empty());

    let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
    let (_, sha, _) = capture(&store, &none, &[], format!("token {secret}\n").as_bytes());
    let blob = std::fs::read_to_string(store.blob(&sha)).unwrap();
    assert_eq!(blob, "token [REDACTED]\n");
    assert_eq!(store.records()[0]["redactions"], 1);

    // init wrote the root line; the directory also ignores itself.
    let gitignore = std::fs::read_to_string(store.project().join(".gitignore")).unwrap();
    assert!(
        gitignore.lines().any(|l| l == "/.agent/captures/"),
        "{gitignore}"
    );
    assert!(store.captures().join(".gitignore").is_file());
}

/// A really-running `dreamd watch`, killed on drop.
struct Watch(Child);

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn with_a_live_daemon_captures_go_through_it() {
    let store = seed();
    let sock = store.home.path().join("d.sock");
    let mut watch = Watch(
        dreamd(store.project(), store.home.path(), &sock)
            .arg("watch")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + TIMEOUT;
    while !dreamd_core::server::is_daemon_socket_live(&sock) {
        assert!(watch.0.try_wait().unwrap().is_none(), "watch exited");
        assert!(
            Instant::now() < deadline,
            "watch never bound {}",
            sock.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let children: Vec<Child> = (0..10)
        .map(|i| {
            spawn_capture(
                &store,
                &sock,
                &[],
                format!("{DETAIL} daemon {i}\n").as_bytes(),
            )
        })
        .collect();
    let mut ids = Vec::new();
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", describe(&out));
        let (id, _, via) = parse_captured(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(via, "daemon", "{}", describe(&out));
        ids.push(id);
    }
    assert_eq!(store.records().len(), 10);

    let out = run(&store, &sock, &["recall", "--exact", "-k", "20", DETAIL]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    for id in &ids {
        let (tier, _, _) = source_line(&stdout, id).unwrap_or_else(|| panic!("{id}: {stdout}"));
        assert_eq!(tier, "VERBATIM");
    }
    drop(watch);
}

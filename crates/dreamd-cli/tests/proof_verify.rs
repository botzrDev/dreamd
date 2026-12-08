//! DMD-128: `dreamd proof` writes a membership proof under a signed stored
//! root, and `dreamd verify` checks it, a forget receipt and a copy of the
//! store offline, and rejects tampered ones.
//!
//! The test drives the real binary with no daemon, with the environment rules
//! of `provenance_stored_root.rs` (test files share no helpers, so `Env` and
//! the fixture are copied). The log is written by hand: an import, as a
//! fixture may.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn dreamd_bin() -> &'static str {
    env!("CARGO_BIN_EXE_dreamd")
}

/// One test's `HOME`, empty `XDG_CONFIG_HOME`, socket folder and project.
struct Env {
    home: tempfile::TempDir,
    xdg: tempfile::TempDir,
    sock_dir: tempfile::TempDir,
    project: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir().expect("home tempdir"),
            xdg: tempfile::tempdir().expect("XDG_CONFIG_HOME tempdir"),
            sock_dir: tempfile::tempdir().expect("socket tempdir"),
            project: tempfile::tempdir().expect("project tempdir"),
        }
    }

    fn project(&self) -> &Path {
        self.project.path()
    }

    /// Run `dreamd args` in the project with the test's environment rules.
    fn run(&self, args: &[&str]) -> Output {
        Command::new(dreamd_bin())
            .current_dir(self.project())
            .args(args)
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.xdg.path())
            .env("DREAMD_SOCK", self.sock_dir.path().join("d.sock"))
            .env("DREAMD_LOG", "off")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("DREAMD_LAUNCHER")
            .env_remove("DREAMD_LOG_FORMAT")
            .env_remove("SOURCE_DATE_EPOCH")
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|e| panic!("run dreamd {args:?}: {e}"))
    }

    /// Run `dreamd args`; panics unless it exits 0. Returns stdout.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", describe(&out));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn agent(&self) -> PathBuf {
        self.project().join(".agent")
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

/// One log line: a record `days` before now.
fn line(id: &str, days: f64, skill_action: &str, pain: f64, content: &str) -> String {
    let timestamp = chrono::Utc::now() - chrono::Duration::seconds((days * 86_400.0) as i64);
    let record = serde_json::json!({
        "schema_version": "1.0.0",
        "id": id,
        "timestamp": timestamp.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "pain": pain,
        "importance": pain,
        "pinned": false,
        "skill_action": skill_action,
        "source_harness": "claude-code",
        "content": content,
    });
    format!("{record}\n")
}

/// `dreamd init`, three events in one cluster, and two `dreamd dream --no-llm`:
/// the cycle writes a lesson, so the ledger holds `index_doc`,
/// `lesson_citation` and `recurrence` edges.
fn store_after_one_cycle() -> Env {
    let env = Env::new();
    std::fs::write(
        env.project().join("Cargo.toml"),
        "[package]\nname = \"proof-verify\"\nversion = \"0.0.0\"\n",
    )
    .expect("project marker");
    env.ok(&["init", "--quiet"]);
    let log = [
        line(
            "evt_01ARZ3NDEKTSV4RRFFQ69G5FA0",
            1.0,
            "rust::clippy",
            6.0,
            "clippy A: deny warnings in CI",
        ),
        line(
            "evt_01ARZ3NDEKTSV4RRFFQ69G5FA1",
            2.0,
            "rust::clippy",
            6.0,
            "clippy B: fix needless_borrow before merging",
        ),
        line(
            "evt_01ARZ3NDEKTSV4RRFFQ69G5FA2",
            3.0,
            "rust::clippy",
            6.0,
            "clippy C: run clippy with all targets",
        ),
    ]
    .concat();
    std::fs::write(env.agent().join("episodic/AGENT_LEARNINGS.jsonl"), log).expect("write the log");
    env.ok(&["dream", "--no-llm", "--no-commit"]);
    // The first cycle's root is stored before the index pass appends the
    // `index_doc` edges of events the lesson does not cite; the second
    // cycle's root covers them.
    env.ok(&["dream", "--no-llm", "--no-commit"]);
    env
}

const ID: &str = "evt_01ARZ3NDEKTSV4RRFFQ69G5FA1";

fn public_key(env: &Env) -> String {
    let key: serde_json::Value = serde_json::from_slice(
        &std::fs::read(env.home.path().join(".agent/provenance_key.json")).expect("key"),
    )
    .expect("key JSON");
    key["public_key"].as_str().unwrap().to_owned()
}

/// `dreamd verify args` from the project; (exit, stdout).
fn verify(env: &Env, args: &[&str]) -> (Option<i32>, String) {
    let mut argv = vec!["verify"];
    argv.extend_from_slice(args);
    let out = env.run(&argv);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn a_proof_verifies_and_a_tampered_one_does_not() {
    let env = store_after_one_cycle();
    let proof = env.project().join("proof.json");
    let summary = env.ok(&["proof", ID, "--out", proof.to_str().unwrap()]);
    assert!(
        summary.starts_with(&format!("proof={} event={ID} root=", proof.display())),
        "{summary}"
    );
    assert!(summary.trim_end().ends_with("signed=true"), "{summary}");

    // Printed to stdout without --out: the same line.
    assert_eq!(
        env.ok(&["proof", ID]).as_bytes(),
        std::fs::read(&proof).unwrap()
    );

    let key = public_key(&env);
    let p = proof.to_str().unwrap();
    let (code, out) = verify(&env, &[p, "--key", &key, "--store", "."]);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains(&format!("verify: ok proof={p} event={ID} root=")),
        "{out}"
    );
    assert!(out.contains("verify: store="), "{out}");
    assert!(out.trim_end().ends_with("verify: ok"), "{out}");

    // Another event id with the same path.
    let text = std::fs::read_to_string(&proof).unwrap();
    let tampered = env.project().join("tampered.json");
    std::fs::write(
        &tampered,
        text.replace(ID, "evt_01ARZ3NDEKTSV4RRFFQ69G5FA2"),
    )
    .unwrap();
    let (code, out) = verify(&env, &[tampered.to_str().unwrap()]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("reason=root_mismatch"), "{out}");
    assert!(out.contains("verify: 1 fault(s)"), "{out}");

    // A key that is not the one pinned.
    let other = "0".repeat(64);
    let (code, out) = verify(&env, &[p, "--key", &other]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("reason=untrusted_key"), "{out}");
}

#[test]
fn verify_store_reports_an_edited_ledger_and_a_proof_from_elsewhere() {
    let env = store_after_one_cycle();
    let proof = env.project().join("proof.json");
    env.ok(&["proof", ID, "--out", proof.to_str().unwrap()]);

    // A copy of the provenance folder, as an auditor gets it.
    let copy = tempfile::tempdir().unwrap();
    let src = env.agent().join(".dreamd/provenance");
    for f in ["ledger.jsonl", "roots.jsonl"] {
        std::fs::copy(src.join(f), copy.path().join(f)).unwrap();
    }
    let store = copy.path().to_str().unwrap();
    let (code, out) = verify(&env, &["--store", store, proof.to_str().unwrap()]);
    assert_eq!(code, Some(0), "{out}");

    // Swap two covered ledger lines in the copy.
    let ledger = std::fs::read_to_string(copy.path().join("ledger.jsonl")).unwrap();
    let mut lines: Vec<&str> = ledger.lines().collect();
    lines.swap(0, 1);
    std::fs::write(copy.path().join("ledger.jsonl"), lines.join("\n") + "\n").unwrap();
    let (code, out) = verify(&env, &["--store", store]);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("verify: fault store reason=bytes_changed roots_line=1"),
        "{out}"
    );

    // A store whose roots do not include the proof's root.
    std::fs::write(copy.path().join("roots.jsonl"), b"").unwrap();
    std::fs::write(copy.path().join("ledger.jsonl"), ledger).unwrap();
    let (code, out) = verify(&env, &["--store", store, proof.to_str().unwrap()]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("reason=root_not_in_store"), "{out}");
}

#[test]
fn a_receipt_verifies_against_its_removal_record() {
    let env = store_after_one_cycle();
    let receipt = env.project().join("receipt.json");
    let out = env.run(&["forget", "--proof", receipt.to_str().unwrap(), ID]);
    // Exit 3 is a committed forget whose rescan found the event in the
    // first cycle's autosnap object, which the second cycle unnamed and
    // which stays for its hour of grace. The receipt and record are written.
    assert!(
        matches!(out.status.code(), Some(0 | 3)),
        "{}",
        describe(&out)
    );

    // The forgotten id stays a leaf: its old edges are kept by design.
    let proof = env.project().join("proof.json");
    env.ok(&["proof", ID, "--out", proof.to_str().unwrap()]);

    let r = receipt.to_str().unwrap();
    let key = public_key(&env);
    let (code, out) = verify(
        &env,
        &["--store", ".", "--key", &key, r, proof.to_str().unwrap()],
    );
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains(&format!("verify: ok receipt={r} event={ID} root=")),
        "{out}"
    );
    assert!(out.contains(" removals_line=1"), "{out}");
    assert!(
        out.contains("verify: store=") && out.contains("removals=1"),
        "{out}"
    );

    // One byte of the receipt changed.
    let text = std::fs::read_to_string(&receipt).unwrap();
    std::fs::write(
        &receipt,
        text.replacen("\"removed\":true", "\"removed\":false", 1),
    )
    .unwrap();
    let (code, out) = verify(&env, &["--store", ".", r]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("reason=bad_signature"), "{out}");
}

#[test]
fn proof_and_verify_usage_errors() {
    let env = store_after_one_cycle();
    assert_eq!(env.run(&["proof", "not-an-id"]).status.code(), Some(2));
    let out = env.run(&["proof", "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV"]);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not in the provenance ledger"));

    assert_eq!(verify(&env, &[]).0, Some(2));
    assert_eq!(
        verify(&env, &["--store", "/nonexistent-dreamd-store"]).0,
        Some(2)
    );
    assert_eq!(verify(&env, &["--store", ".", "--key", "abc"]).0, Some(2));

    let junk = env.project().join("junk.json");
    std::fs::write(&junk, b"{\"schema_version\":\"something/1.0\"}\n").unwrap();
    let (code, out) = verify(&env, &[junk.to_str().unwrap()]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("reason=unknown_file"), "{out}");
}

/// Every file under `dir`, read as text, joined.
fn all_text(dir: &Path) -> String {
    let mut text = String::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            text.push_str(&all_text(&path));
        } else {
            text.push_str(&String::from_utf8_lossy(&std::fs::read(&path).unwrap()));
        }
    }
    text
}

#[test]
fn an_audit_bundle_verifies_offline_and_holds_no_memory_content() {
    let env = store_after_one_cycle();
    let receipt = env.project().join("receipt.json");
    let out = env.run(&["forget", "--proof", receipt.to_str().unwrap(), ID]);
    assert!(
        matches!(out.status.code(), Some(0 | 3)),
        "{}",
        describe(&out)
    );

    let bundle = env.project().join("bundle");
    let b = bundle.to_str().unwrap();
    let summary = env.ok(&[
        "audit",
        "export",
        "--out",
        b,
        "--receipt",
        receipt.to_str().unwrap(),
    ]);
    assert!(
        summary.starts_with(&format!("audit: bundle={b} files=7 ")),
        "{summary}"
    );
    assert!(summary.contains(" removals=1 receipts=1 "), "{summary}");
    // DMD-252: the label lines travel with the bundle (none here: the log
    // was imported by hand and never migrated).
    assert!(
        summary.contains(" receipts=1 labels=0 review=0 "),
        "{summary}"
    );
    assert!(summary.contains(" signed=true key="), "{summary}");
    assert!(
        summary.contains(&format!("audit: check it with: dreamd verify --bundle {b}")),
        "{summary}"
    );

    // The auditor's machine: no project, only the folder and the key.
    let key = public_key(&env);
    let (code, out) = verify(&env, &["--bundle", b, "--key", &key]);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains(&format!("verify: bundle={b} created_at=")),
        "{out}"
    );
    assert!(
        out.contains("verify: store=") && out.contains("removals=1"),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "verify: ok receipt={b}/receipts/receipt.json event={ID}"
        )),
        "{out}"
    );
    assert!(out.trim_end().ends_with("verify: ok"), "{out}");

    // Ids and hashes only: no event text from the log.
    let text = all_text(&bundle);
    for content in ["clippy A:", "clippy B:", "clippy C:"] {
        assert!(!text.contains(content), "{content} in the bundle");
    }

    // A second export into the same folder refuses.
    let again = env.run(&["audit", "export", "--out", b]);
    assert_eq!(again.status.code(), Some(1), "{}", describe(&again));

    // A removal record deleted from the copy: the manifest and the stored
    // root that covered it both say so.
    std::fs::write(bundle.join("removals.jsonl"), b"").unwrap();
    let (code, out) = verify(&env, &["--bundle", b]);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("verify: fault bundle reason=file_changed file=removals.jsonl"),
        "{out}"
    );
    assert!(
        out.contains("verify: fault store reason=removals_shorter"),
        "{out}"
    );
    assert!(out.contains("reason=no_removal_record"), "{out}");
}

#[test]
fn verify_store_checks_the_label_lines_with_no_key_and_no_project() {
    // DMD-252: label lines carry no signature of their own; the signed
    // stored roots cover them, and each line must parse with its label's rank.
    let env = store_after_one_cycle();
    // Label the imported events, and store a root that covers the lines.
    env.ok(&["labels", "migrate"]);
    env.ok(&["dream", "--no-llm", "--no-commit"]);
    let copy = tempfile::tempdir().unwrap();
    for name in [
        "ledger.jsonl",
        "roots.jsonl",
        "removals.jsonl",
        "labels.jsonl",
    ] {
        let from = env.agent().join(".dreamd/provenance").join(name);
        if from.exists() {
            std::fs::copy(&from, copy.path().join(name)).unwrap();
        }
    }
    let dir = copy.path().to_str().unwrap();
    let (code, out) = verify(&env, &["--store", dir]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains(" labels=3 review=0\n"), "{out}");

    // Raise one covered label by hand: the stored roots no longer match.
    let labels = copy.path().join("labels.jsonl");
    let text = std::fs::read_to_string(&labels).unwrap();
    assert!(text.contains("\"label\":\"legacy\",\"rank\":10"), "{text}");
    let raised = text.replacen(
        "\"label\":\"legacy\",\"rank\":10",
        "\"label\":\"daemon\",\"rank\":40",
        1,
    );
    std::fs::write(&labels, &raised).unwrap();
    let (code, out) = verify(&env, &["--store", dir]);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("verify: fault store reason=labels_changed"),
        "{out}"
    );

    // A line appended after the roots is not covered, but must still parse.
    std::fs::write(&labels, format!("{text}not a label\n")).unwrap();
    let (code, out) = verify(&env, &["--store", dir]);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("verify: fault store reason=corrupt_label labels_line=4"),
        "{out}"
    );
    assert!(!out.contains("labels_changed"), "{out}");
}

#[test]
fn audit_export_usage_errors() {
    let env = Env::new();
    let out = env.run(&["audit", "export", "--out", "b"]);
    assert_eq!(out.status.code(), Some(2), "{}", describe(&out));
    assert_eq!(
        verify(&env, &["--bundle", "/nonexistent-dreamd-bundle"]).0,
        Some(2)
    );
    let out = env.run(&["verify", "--bundle", ".", "--store", "."]);
    assert_eq!(out.status.code(), Some(2), "{}", describe(&out));
}

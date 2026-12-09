//! DMD-125: a dream cycle stores the provenance ledger's root, and
//! `dreamd doctor --provenance` reports a hand edit of the ledger that the
//! edge checks alone cannot see.
//!
//! Before this change the root was recomputed on demand and stored nowhere,
//! so swapping two ledger lines, or cutting the last one when its event has
//! another edge, left `doctor --provenance` at `ok`.
//!
//! The test drives the real binary with no daemon, with the environment rules
//! of `promotion_rule.rs` (test files share no helpers, so `Env` is copied).
//! The log is written by hand: an import, as a fixture may.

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

fn ledger_path(env: &Env) -> PathBuf {
    env.agent().join(".dreamd/provenance/ledger.jsonl")
}

fn roots_path(env: &Env) -> PathBuf {
    env.agent().join(".dreamd/provenance/roots.jsonl")
}

/// `dreamd init`, three events in one cluster, and `dreamd dream --no-llm`:
/// the cycle writes a lesson, so the ledger holds `index_doc`,
/// `lesson_citation` and `recurrence` edges.
fn store_after_one_cycle() -> Env {
    let env = Env::new();
    std::fs::write(
        env.project().join("Cargo.toml"),
        "[package]\nname = \"stored-root\"\nversion = \"0.0.0\"\n",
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
    env
}

fn doctor_provenance(env: &Env) -> (Option<i32>, String) {
    let out = env.run(&["doctor", "--provenance"]);
    let provenance: String = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with("provenance:"))
        .map(|l| format!("{l}\n"))
        .collect();
    (out.status.code(), provenance)
}

#[test]
fn a_dream_cycle_stores_the_root_and_doctor_agrees() {
    let env = store_after_one_cycle();

    let roots = std::fs::read_to_string(roots_path(&env)).expect("the cycle stores a root");
    assert_eq!(roots.lines().count(), 1, "one stored root: {roots}");
    let stored: serde_json::Value = serde_json::from_str(roots.trim_end()).expect("JSON");
    assert_eq!(stored["schema_version"], "provenance-root/1.3");
    // DMD-38: signed by the key the cycle created in the test's home.
    let key: serde_json::Value = serde_json::from_slice(
        &std::fs::read(env.home.path().join(".agent/provenance_key.json")).expect("key"),
    )
    .expect("key JSON");
    assert_eq!(stored["signature"]["alg"], "ed25519");
    assert_eq!(stored["signature"]["public_key"], key["public_key"]);
    assert!(!env.agent().join("provenance_key.json").exists());
    let ledger = std::fs::read(ledger_path(&env)).expect("the cycle writes edges");
    assert!(stored["ledger_bytes"].as_u64().unwrap() > 0);
    assert!(stored["ledger_bytes"].as_u64().unwrap() <= ledger.len() as u64);

    let (_, provenance) = doctor_provenance(&env);
    let root = stored["root"].as_str().unwrap();
    assert!(provenance.contains("provenance: ok root="), "{provenance}");
    assert!(
        provenance.contains(&format!("provenance: stored_roots=1 last_root={root} ")),
        "{provenance}"
    );
    assert!(!provenance.contains("stored_root_mismatch"), "{provenance}");
    assert!(
        provenance.contains("provenance: signed_roots=1 unsigned_roots=0 keys="),
        "{provenance}"
    );
}

/// DMD-38: someone without the key edits the ledger and rewrites the stored
/// root's hashes and Merkle root to match. Before signing, that edit was
/// invisible; now the signature no longer verifies.
#[test]
fn doctor_reports_a_stored_root_rewritten_without_the_key() {
    let env = store_after_one_cycle();
    let ledger = std::fs::read_to_string(ledger_path(&env)).unwrap();
    let mut lines: Vec<&str> = ledger.lines().collect();
    lines.swap(0, 1);
    let edited = lines.join("\n") + "\n";
    std::fs::write(ledger_path(&env), &edited).unwrap();

    let roots = std::fs::read_to_string(roots_path(&env)).unwrap();
    let mut stored: serde_json::Value = serde_json::from_str(roots.trim_end()).unwrap();
    let covered = &edited.as_bytes()[..stored["ledger_bytes"].as_u64().unwrap() as usize];
    use sha2::Digest;
    let sha: String = sha2::Sha256::digest(covered)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    stored["ledger_sha256"] = serde_json::Value::String(sha);
    std::fs::write(roots_path(&env), format!("{stored}\n")).unwrap();

    let (code, after) = doctor_provenance(&env);
    assert_eq!(code, Some(1), "{after}");
    assert!(
        after.contains("provenance: bad_signature roots_line=1 "),
        "{after}"
    );
    assert!(!after.contains("reason=bytes_changed"), "{after}");
    assert!(
        after.contains("[WARNING: a stored root's signature is missing or does not verify"),
        "{after}"
    );
}

#[test]
fn doctor_reports_two_swapped_ledger_lines() {
    let env = store_after_one_cycle();
    let (_, before) = doctor_provenance(&env);
    assert!(before.contains("provenance: ok root="), "{before}");

    let ledger = std::fs::read_to_string(ledger_path(&env)).unwrap();
    let mut lines: Vec<&str> = ledger.lines().collect();
    assert!(lines.len() >= 2, "{ledger}");
    lines.swap(0, 1);
    std::fs::write(ledger_path(&env), lines.join("\n") + "\n").unwrap();

    let (code, after) = doctor_provenance(&env);
    assert_eq!(code, Some(1), "{after}");
    assert!(
        after.contains("provenance: stored_root_mismatch roots_line=1 reason=bytes_changed "),
        "{after}"
    );
    assert!(
        after
            .contains("[WARNING: the ledger changed after a stored root; it may have been edited]"),
        "{after}"
    );
    assert!(!after.contains("provenance: ok"), "{after}");
    // The edge checks alone see nothing: same lines, same set of events.
    assert!(!after.contains("provenance: orphan"), "{after}");
    assert!(!after.contains("provenance: corrupt"), "{after}");
}

#[test]
fn doctor_reports_a_deleted_ledger() {
    let env = store_after_one_cycle();
    std::fs::remove_file(ledger_path(&env)).unwrap();

    let (code, after) = doctor_provenance(&env);
    assert_eq!(code, Some(1), "{after}");
    assert!(
        after.contains("provenance: stored_root_mismatch roots_line=1 reason=ledger_shorter "),
        "{after}"
    );
}

fn removals_path(env: &Env) -> PathBuf {
    env.agent().join(".dreamd/provenance/removals.jsonl")
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// DMD-143: a forget without `--proof` still leaves a signed removal record,
/// and `doctor --provenance` lists it.
#[test]
fn a_forget_without_proof_leaves_a_removal_record() {
    let env = store_after_one_cycle();
    let id = "evt_01ARZ3NDEKTSV4RRFFQ69G5FA1";
    let out = env.run(&["forget", id]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));

    let text = std::fs::read_to_string(removals_path(&env)).expect("a removal record");
    assert_eq!(text.lines().count(), 1, "{text}");
    let record: serde_json::Value = serde_json::from_str(text.trim_end()).unwrap();
    assert_eq!(record["schema_version"], "removal/1.1");
    assert_eq!(record["event_id"], id);
    // DMD-251: the forgotten event's label, the cap a lesson that used it
    // reads until the next cycle.
    let cap = record["label"].as_str().expect("a label");
    assert!(
        ["unknown", "legacy", "local_unverified"].contains(&cap),
        "{text}"
    );
    assert!(record["rank"].is_u64(), "{text}");
    assert_eq!(record["signature"]["alg"], "ed25519");
    assert_eq!(record["receipt_sha256"].as_str().unwrap().len(), 64);
    // Ids and hashes only, never the event's content.
    assert!(!text.contains("needless_borrow"), "{text}");

    // The last stored root covers the record.
    let roots = std::fs::read_to_string(roots_path(&env)).unwrap();
    let last: serde_json::Value = serde_json::from_str(roots.lines().last().unwrap()).unwrap();
    assert_eq!(last["removals_lines"], 1);
    assert_eq!(last["removals_bytes"], text.len() as u64);

    let (_, provenance) = doctor_provenance(&env);
    assert!(
        provenance.contains("provenance: removal removals_line=1 at="),
        "{provenance}"
    );
    assert!(
        provenance.contains(&format!(" event={id} key=")),
        "{provenance}"
    );
    assert!(
        provenance.contains("provenance: removals=1\n"),
        "{provenance}"
    );
    assert!(
        !provenance.contains("removal_root_mismatch"),
        "{provenance}"
    );
    assert!(!provenance.contains("stored_root_mismatch"), "{provenance}");
    assert!(!provenance.contains("bad_signature"), "{provenance}");
}

/// DMD-143: with `--proof`, the record holds the hash of the receipt file;
/// deleting the record afterwards is caught by the stored root.
#[test]
fn a_removal_record_hashes_the_receipt_and_its_deletion_is_caught() {
    let env = store_after_one_cycle();
    let id = "evt_01ARZ3NDEKTSV4RRFFQ69G5FA1";
    let receipt = env.project().join("receipt.json");
    let out = env.run(&["forget", "--proof", receipt.to_str().unwrap(), id]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));

    let text = std::fs::read_to_string(removals_path(&env)).unwrap();
    let record: serde_json::Value = serde_json::from_str(text.trim_end()).unwrap();
    let receipt_bytes = std::fs::read(&receipt).unwrap();
    assert_eq!(record["receipt_sha256"], sha256_hex(&receipt_bytes));
    let receipt_json: serde_json::Value = serde_json::from_slice(&receipt_bytes).unwrap();
    assert_eq!(record["ledger_root"], receipt_json["root"]);

    std::fs::write(removals_path(&env), b"").unwrap();
    let (code, after) = doctor_provenance(&env);
    assert_eq!(code, Some(1), "{after}");
    assert!(after.contains("reason=removals_shorter"), "{after}");
    assert!(
        after.contains("[WARNING: a removal record was edited, deleted or does not match"),
        "{after}"
    );
}

/// DMD-114: the ledger keeps a forgotten event's id on purpose. After a
/// forget, its old edges are printed as `forgotten` with the removal record
/// that explains them, and `doctor --provenance` passes. Without that record
/// they are orphans again and fail it.
#[test]
fn a_forgotten_id_stays_in_the_ledger_and_doctor_passes() {
    let env = store_after_one_cycle();
    let id = "evt_01ARZ3NDEKTSV4RRFFQ69G5FA1";
    let receipt = env.project().join("receipt.json");
    let ledger_before = std::fs::read(ledger_path(&env)).unwrap();
    let out = env.run(&["forget", "--proof", receipt.to_str().unwrap(), id]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));

    // The id stays: forget appends, never rewrites, the ledger.
    let ledger_after = std::fs::read(ledger_path(&env)).unwrap();
    assert!(ledger_after.starts_with(&ledger_before));
    let ledger_text = String::from_utf8(ledger_after).unwrap();
    // DMD-251: a `lesson_input` line is not a Merkle leaf and never an
    // orphan, so it is left out of the count the receipt matches.
    let id_edges = ledger_text
        .lines()
        .filter(|l| l.contains(&format!("\"from\":\"{id}\"")))
        .filter(|l| !l.contains("\"kind\":\"lesson_input\""))
        .count();
    assert!(id_edges > 0, "{ledger_text}");

    // The receipt lists the same edges as orphans, and the rescan keeps the
    // ledger under `kept_by_design`.
    let receipt_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
    let orphans = receipt_json["orphans"].as_array().unwrap();
    assert_eq!(orphans.len(), id_edges, "{receipt_json}");
    let kept = receipt_json["verification"]["kept_by_design"]
        .as_array()
        .unwrap();
    assert!(
        kept.iter()
            .any(|k| k["area"] == "ledger" && k["match"] == "id"),
        "{receipt_json}"
    );

    let (code, provenance) = doctor_provenance(&env);
    assert_eq!(code, Some(0), "{provenance}");
    assert!(provenance.contains("provenance: ok root="), "{provenance}");
    assert!(!provenance.contains("provenance: orphan "), "{provenance}");
    for orphan in orphans {
        let line = format!(
            "provenance: forgotten line={} kind={} from={id} to={} removals_line=1\n",
            orphan["line"],
            orphan["kind"].as_str().unwrap(),
            orphan["to"].as_str().unwrap()
        );
        assert!(provenance.contains(&line), "{line} in {provenance}");
    }
    assert!(
        provenance.contains(&format!("provenance: forgotten_edges={id_edges}\n")),
        "{provenance}"
    );
    // The receipt's root is the ledger root doctor recomputes: the id is
    // still a leaf, so nothing about the root changes.
    let root = receipt_json["root"].as_str().unwrap();
    assert!(
        provenance.contains(&format!("provenance: ok root={root}\n")),
        "{provenance}"
    );

    // With the record gone, nothing explains the edges: they are orphans.
    std::fs::write(removals_path(&env), b"").unwrap();
    let (code, after) = doctor_provenance(&env);
    assert_eq!(code, Some(1), "{after}");
    assert!(
        after.contains(&format!("provenance: orphan line={} ", orphans[0]["line"])),
        "{after}"
    );
    assert!(!after.contains("provenance: forgotten"), "{after}");
}

/// `dreamd doctor --trust`; (exit, stdout).
fn doctor_trust(env: &Env) -> (Option<i32>, String) {
    let out = env.run(&["doctor", "--trust"]);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn doctor_trust_checks_the_label_lines_and_counts_labels() {
    // DMD-252. The log was imported by hand, so its events have no label
    // line until `dreamd labels migrate` gives each one `legacy`.
    let env = store_after_one_cycle();
    let (code, out) = doctor_trust(&env);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("dreamd labels migrate --dry-run"), "{out}");
    env.ok(&["labels", "migrate"]);
    env.ok(&["dream", "--no-llm", "--no-commit"]);
    let (code, out) = doctor_trust(&env);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("trust: ok labels_lines=3 live_events=3\n"),
        "{out}"
    );
    assert!(
        out.contains(
            "trust: labels unknown=0 legacy=3 local_unverified=0 registered_client=0 daemon=0\n"
        ),
        "{out}"
    );
    assert!(out.contains("trust: channels migration=3\n"), "{out}");
    assert!(
        out.contains("trust: counter_rollback=0 harness_mismatch=0 registered_clients=0\n"),
        "{out}"
    );

    // An event appended with no label line is a fault, and reads unknown.
    let log = env.agent().join("episodic/AGENT_LEARNINGS.jsonl");
    let mut text = std::fs::read_to_string(&log).unwrap();
    text.push_str(&line(
        "evt_01ARZ3NDEKTSV4RRFFQ69G5FA9",
        0.5,
        "rust::clippy",
        6.0,
        "clippy D",
    ));
    std::fs::write(&log, text).unwrap();
    let (code, out) = doctor_trust(&env);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("trust: unlabelled_event event=evt_01ARZ3NDEKTSV4RRFFQ69G5FA9\n"),
        "{out}"
    );
    assert!(out.contains("trust: 1 fault(s)"), "{out}");
    assert!(out.contains("channels migration=3 none=1"), "{out}");

    // A covered label line edited by hand.
    let labels = env.agent().join(".dreamd/provenance/labels.jsonl");
    let raised = std::fs::read_to_string(&labels).unwrap().replacen(
        "\"channel\":\"migration\"",
        "\"channel\":\"daemon___\"",
        1,
    );
    std::fs::write(&labels, raised).unwrap();
    let (code, out) = doctor_trust(&env);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("trust: labels_changed roots_line="), "{out}");
    // --provenance sees it too.
    let (_, out) = doctor_provenance(&env);
    assert!(out.contains("reason=labels_changed"), "{out}");
}

#[test]
fn doctor_trust_reports_lessons_resting_on_one_observer() {
    // DMD-254. Every event was migrated, so every source's observer is
    // `local`, and each lesson rests on that one observer. Report only: the
    // run stays clean.
    let env = store_after_one_cycle();
    env.ok(&["labels", "migrate"]);
    env.ok(&["dream", "--no-llm", "--no-commit"]);
    let (code, out) = doctor_trust(&env);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains(
            "trust: single_observer_lessons=1\n\
             trust: single_observer lesson=lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FA0 observer=local sources=3\n"
        ),
        "{out}"
    );
    assert!(!out.contains("fault"), "{out}");
}

#[test]
fn the_review_holds_an_unknown_lesson_and_doctor_and_review_list_count_it() {
    // DMD-129. The log was imported by hand, so its events read `unknown`
    // until `dreamd labels migrate`. With the review on and the default
    // threshold `legacy`, the cycle holds the lesson for review.
    let env = Env::new();
    std::fs::write(
        env.project().join("Cargo.toml"),
        "[package]\nname = \"review\"\nversion = \"0.0.0\"\n",
    )
    .expect("project marker");
    env.ok(&["init", "--quiet"]);
    let out = env.ok(&["review", "list"]);
    assert!(
        out.starts_with("review: off review_min=legacy held=0\n"),
        "{out}"
    );

    let config = env.agent().join(".dreamd/config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap_or_default();
    text.push_str("\n[trust]\nreview = \"on\"\n");
    std::fs::write(&config, text).unwrap();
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

    assert!(!env.agent().join("semantic/LESSONS.md").exists());
    let held = env
        .agent()
        .join("held/lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FA0.md");
    assert!(held.exists());

    let out = env.ok(&["review", "list"]);
    assert!(
        out.starts_with("review: on review_min=legacy held=1\n"),
        "{out}"
    );
    assert!(
        out.contains(
            "held lesson=lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FA0 label=unknown held_at=unknown \
             review_min=legacy"
        ),
        "{out}"
    );
    assert!(
        out.contains("file=.agent/held/lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FA0.md\n"),
        "{out}"
    );

    // doctor --trust: the unlabelled events are the only faults; the hold
    // is reported, never a fault.
    env.ok(&["labels", "migrate"]);
    let (code, out) = doctor_trust(&env);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains(
            "trust: review=on review_min=legacy held=1 released=0 rejected=0 withdrawn=0\n"
        ),
        "{out}"
    );
    assert!(
        out.contains("trust: review last_cycle promoted=0 held=1 at="),
        "{out}"
    );
    assert!(
        out.contains(
            "trust: held lesson=lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FA0 label=unknown review_min=legacy"
        ),
        "{out}"
    );

    // The next cycle sees the lesson at `legacy` now: it stays held.
    env.ok(&["dream", "--no-llm", "--no-commit"]);
    let (_, out) = doctor_trust(&env);
    assert!(out.contains("held=1 released=0"), "{out}");
    assert!(
        out.contains("trust: held lesson=lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FA0 label=legacy"),
        "{out}"
    );
    assert!(!env.agent().join("semantic/LESSONS.md").exists());

    // A covered review line edited by hand is a fault.
    let review = env.agent().join(".dreamd/provenance/review.jsonl");
    let text = std::fs::read_to_string(&review).unwrap();
    std::fs::write(&review, text.replacen("\"held\"", "\"gone\"", 1)).unwrap();
    let (code, out) = doctor_trust(&env);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("trust: review_changed roots_line="), "{out}");
    let (_, out) = doctor_provenance(&env);
    assert!(out.contains("reason=review_changed"), "{out}");
}

/// A store with the review on and one lesson held for review.
fn held_env(git: bool) -> Env {
    let env = Env::new();
    if git {
        git2::Repository::init(env.project()).expect("git init");
    }
    std::fs::write(
        env.project().join("Cargo.toml"),
        "[package]\nname = \"review\"\nversion = \"0.0.0\"\n",
    )
    .expect("project marker");
    env.ok(&["init", "--quiet"]);
    let config = env.agent().join(".dreamd/config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap_or_default();
    text.push_str("\n[trust]\nreview = \"on\"\n");
    std::fs::write(&config, text).unwrap();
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
            "clippy B: fix needless_borrow",
        ),
        line(
            "evt_01ARZ3NDEKTSV4RRFFQ69G5FA2",
            3.0,
            "rust::clippy",
            6.0,
            "clippy C: all targets",
        ),
    ]
    .concat();
    std::fs::write(env.agent().join("episodic/AGENT_LEARNINGS.jsonl"), log).expect("write the log");
    let args: &[&str] = if git {
        &["dream", "--no-llm"]
    } else {
        &["dream", "--no-llm", "--no-commit"]
    };
    env.ok(args);
    assert!(env
        .agent()
        .join("held/lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FA0.md")
        .exists());
    env
}

const HELD_ID: &str = "lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FA0";

#[test]
fn review_release_promotes_the_lesson_signs_it_and_the_next_cycle_keeps_it() {
    // DMD-129 part 2, in a git repo: the release commits LESSONS.md and
    // moves the baseline, so the next cycle does not read the release as a
    // hand edit (DRM-115 "lesson kept").
    let env = held_env(true);
    let held = std::fs::read(env.agent().join(format!("held/{HELD_ID}.md"))).unwrap();

    let out = env.run(&["review", "release", HELD_ID]);
    assert_ne!(out.status.code(), Some(0), "--reason is required");

    let out = env.ok(&[
        "review",
        "release",
        HELD_ID,
        "--reason",
        "read it; it is right",
    ]);
    assert!(
        out.starts_with(&format!("released lesson={HELD_ID} body_sha256=")),
        "{out}"
    );
    assert!(out.contains(" label=unknown key="), "{out}");
    assert!(out.contains("\ncommit: "), "{out}");
    assert!(!out.contains("commit: none"), "{out}");
    let lessons = env.agent().join("semantic/LESSONS.md");
    assert_eq!(std::fs::read(&lessons).unwrap(), held);
    assert!(!env.agent().join(format!("held/{HELD_ID}.md")).exists());

    // The baseline holds the released bytes.
    use sha2::Digest;
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(env.agent().join(".dreamd/state.json")).unwrap())
            .unwrap();
    assert_eq!(
        state["autobiography_baseline"]["lessons_sha256"].as_str(),
        Some(format!("{:x}", sha2::Sha256::digest(&held)).as_str()),
        "{state}"
    );

    let out = env.ok(&["review", "list"]);
    assert!(
        out.starts_with("review: on review_min=legacy held=0\n"),
        "{out}"
    );

    // The next cycle promotes the endorsed body and keeps no hand edit.
    let out = env.run(&["dream", "--no-llm"]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let all = describe(&out);
    assert!(!all.contains("lesson kept"), "{all}");
    assert!(lessons.exists());
    assert!(!env.agent().join(format!("held/{HELD_ID}.md")).exists());

    env.ok(&["labels", "migrate"]);
    let (code, out) = doctor_trust(&env);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains(
            "trust: review=on review_min=legacy held=0 released=1 rejected=0 withdrawn=0\n"
        ),
        "{out}"
    );
    assert!(
        out.contains("trust: review last_cycle promoted=1 held=0 at="),
        "{out}"
    );

    // Stripping the signature from the release is a fault and endorses
    // nothing. (The stored root catches the edit too.)
    let review = env.agent().join(".dreamd/provenance/review.jsonl");
    let text = std::fs::read_to_string(&review).unwrap();
    let edited: String = text
        .lines()
        .map(|l| match l.find(",\"signature\":") {
            Some(at) if l.contains("\"released\"") => format!("{}}}\n", &l[..at]),
            _ => format!("{l}\n"),
        })
        .collect();
    std::fs::write(&review, edited).unwrap();
    let (code, out) = doctor_trust(&env);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("trust: unsigned_release review_line="),
        "{out}"
    );
}

#[test]
fn review_reject_drops_the_held_lesson_for_good_and_release_needs_a_held_id() {
    let env = held_env(false);
    let out = env.run(&["review", "release", "lsn_evt_nope", "--reason", "x"]);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("no lesson held for review has id lsn_evt_nope"),
        "{}",
        describe(&out)
    );

    // DMD-129 part 3: recall says how many lessons are held, on stderr.
    let out = env.run(&["recall", "clippy"]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("dreamd: withheld=1 reason=held_for_review"),
        "{}",
        describe(&out)
    );

    let out = env.ok(&["review", "reject", HELD_ID, "--reason", "wrong advice"]);
    assert!(
        out.starts_with(&format!("rejected lesson={HELD_ID} body_sha256=")),
        "{out}"
    );
    assert!(!env.agent().join(format!("held/{HELD_ID}.md")).exists());

    env.ok(&["dream", "--no-llm", "--no-commit"]);
    assert!(!env.agent().join("semantic/LESSONS.md").exists());
    assert!(!env.agent().join(format!("held/{HELD_ID}.md")).exists());
    let out = env.ok(&["review", "list"]);
    assert!(
        out.starts_with("review: on review_min=legacy held=0\n"),
        "{out}"
    );
    let (_, out) = doctor_trust(&env);
    assert!(
        out.contains("held=0 released=0 rejected=1 withdrawn=0"),
        "{out}"
    );
}

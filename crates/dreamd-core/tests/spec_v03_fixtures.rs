//! DMD-9: every SPEC v0.3 draft field and record has a fixture that loads.
//!
//! The fixtures in `tests/fixtures/spec-v0.3/` follow the shapes in SPEC.md's
//! sections marked *(v0.3 draft)*. This test checks two things:
//!
//! - **v0.2 compatibility.** The episodic fixture, `x_source` and all, loads
//!   through today's reader ([`episodic::read_all`]) with no line skipped:
//!   a v0.2 reader ignores the new field.
//! - **The draft's rules.** Each `x_source` and each observation record keeps
//!   the format rules the draft states, and every hash in the fixtures is the
//!   real hash of the bytes it names, so the build tickets (DMD-11, DMD-101)
//!   can resolve them.
//!
//! No tier code exists yet; this pins the contract, not an implementation.

use std::fs;
use std::path::{Path, PathBuf};

use dreamd_core::episodic;
use serde_json::Value;
use sha2::{Digest, Sha256};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/spec-v0.3")
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `"<start>-<end>"`, 1-based, inclusive, no leading zeros, start <= end.
fn parse_lines(s: &str) -> Option<(usize, usize)> {
    let (a, b) = s.split_once('-')?;
    let num = |t: &str| {
        let ok = !t.is_empty()
            && t.bytes().all(|c| c.is_ascii_digit())
            && !(t.len() > 1 && t.starts_with('0'));
        ok.then(|| t.parse::<usize>().ok()).flatten()
    };
    let (start, end) = (num(a)?, num(b)?);
    (start >= 1 && start <= end).then_some((start, end))
}

/// The draft's path rule: relative, `/`-separated, no empty, `.` or `..`
/// segment, no `\`.
fn path_ok(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.contains('\\')
        && p.split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Lines `start..=end` of `bytes`, each with its own terminator.
fn span(bytes: &[u8], (start, end): (usize, usize)) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    (end <= lines.len()).then(|| lines[start - 1..end].concat().into_bytes())
}

fn blob_path(sha: &str) -> PathBuf {
    fixtures()
        .join("captures/blobs/sha256")
        .join(&sha[..2])
        .join(&sha[2..])
}

/// A blob's bytes, after checking they hash to its name.
fn read_blob(sha: &str) -> Vec<u8> {
    let bytes = fs::read(blob_path(sha)).unwrap_or_else(|e| panic!("blob {sha}: {e}"));
    assert_eq!(sha256_hex(&bytes), sha, "a blob's name is its SHA-256");
    bytes
}

/// What the draft says a pointer resolves to, against the fixture tree. A
/// code pointer is checked against `source/<file name>` instead of a git
/// commit: the fixture has no repository, and the hash rule is the same.
fn resolves(src: &Value) -> bool {
    let Some(obj) = src.as_object() else {
        return false;
    };
    match obj.get("kind").and_then(Value::as_str) {
        Some("code") => {
            let commit = obj["commit"].as_str().unwrap();
            assert!(
                is_lower_hex(commit, 40) || is_lower_hex(commit, 64),
                "full commit id"
            );
            let path = obj["path"].as_str().unwrap();
            assert!(path_ok(path), "path rule: {path}");
            let lines = parse_lines(obj["lines"].as_str().unwrap()).expect("lines rule");
            let sha = obj["sha256"].as_str().unwrap();
            assert!(is_lower_hex(sha, 64));
            let file = path.rsplit('/').next().unwrap();
            let bytes = fs::read(fixtures().join("source").join(file)).unwrap();
            span(&bytes, lines).is_some_and(|s| sha256_hex(&s) == sha)
        }
        Some("blob") => {
            let sha = obj["sha256"].as_str().unwrap();
            assert!(is_lower_hex(sha, 64));
            if !blob_path(sha).exists() {
                return false;
            }
            let bytes = read_blob(sha);
            match obj.get("lines") {
                None => true,
                Some(l) => {
                    let lines = parse_lines(l.as_str().unwrap()).expect("lines rule");
                    span(&bytes, lines).is_some()
                }
            }
        }
        _ => false,
    }
}

#[test]
fn a_v02_reader_loads_every_v03_event() {
    let path = fixtures().join("AGENT_LEARNINGS.jsonl");
    let lines = fs::read_to_string(&path).unwrap().lines().count();
    let read = episodic::read_all(&path).unwrap();
    assert_eq!(read.len(), lines, "no line skipped for an x_source");
    assert!(read.iter().all(|e| e.schema_version == "1.0.0"));
}

#[test]
fn every_x_source_keeps_the_draft_rules_and_resolves_as_expected() {
    let text = fs::read_to_string(fixtures().join("AGENT_LEARNINGS.jsonl")).unwrap();
    let mut got = Vec::new();
    for line in text.lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        let id = event["id"].as_str().unwrap().to_owned();
        let tier = match event.get("x_source") {
            None => "REPORTED",
            Some(src) => {
                assert!(
                    serde_json::to_vec(src).unwrap().len() <= 512,
                    "x_source is at most 512 bytes"
                );
                if resolves(src) {
                    "CITED"
                } else {
                    "REPORTED"
                }
            }
        };
        got.push((id, tier));
    }
    let want = [
        ("evt_01JFD3K7Q2W8X5V9N4M6B1C0ZA", "CITED"), // code pointer
        ("evt_01JFD3K7Q2W8X5V9N4M6B1C0ZB", "CITED"), // blob span
        ("evt_01JFD3K7Q2W8X5V9N4M6B1C0ZC", "CITED"), // whole blob (uncommitted span)
        ("evt_01JFD3K7Q2W8X5V9N4M6B1C0ZD", "REPORTED"), // no pointer
        ("evt_01JFD3K7Q2W8X5V9N4M6B1C0ZE", "REPORTED"), // unknown kind
    ];
    let want: Vec<(String, &str)> = want.iter().map(|(i, t)| ((*i).to_owned(), *t)).collect();
    assert_eq!(got, want);
}

#[test]
fn a_changed_span_no_longer_resolves() {
    let text = fs::read_to_string(fixtures().join("AGENT_LEARNINGS.jsonl")).unwrap();
    let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    let mut src = first["x_source"].clone();
    src["lines"] = Value::from("4-4");
    assert!(!resolves(&src), "same file, other span: hash differs");
    src["lines"] = Value::from("4-99");
    assert!(!resolves(&src), "span past the end of the file");
    src["kind"] = Value::from("blob");
    src["sha256"] = Value::from("0".repeat(64));
    src.as_object_mut().unwrap().remove("lines");
    assert!(!resolves(&src), "missing blob");
}

#[test]
fn every_observation_record_loads_and_names_its_blob() {
    let text = fs::read_to_string(fixtures().join("captures/OBSERVATIONS.jsonl")).unwrap();
    let mut kinds = Vec::new();
    for line in text.lines() {
        let obs: Value = serde_json::from_str(line).unwrap();
        assert_eq!(obs["schema_version"], "1.0.0");
        let id = obs["id"].as_str().unwrap();
        let ulid = id.strip_prefix("obs_").expect("obs_ id");
        assert_eq!(ulid.len(), 26);
        assert!(ulid.parse::<ulid::Ulid>().is_ok(), "obs_ + ULID: {id}");
        chrono::DateTime::parse_from_rfc3339(obs["timestamp"].as_str().unwrap()).unwrap();
        assert!(!obs["source_harness"].as_str().unwrap().is_empty());
        if let Some(label) = obs.get("label") {
            assert!(label.as_str().unwrap().len() <= 256);
        }
        let sha = obs["sha256"].as_str().unwrap();
        let blob = read_blob(sha);
        assert_eq!(obs["bytes"].as_u64().unwrap(), blob.len() as u64);
        assert!(std::str::from_utf8(&blob).is_ok(), "captured text is UTF-8");
        obs["redactions"].as_u64().unwrap();
        // No episodic ranking fields: observations stay out of clustering,
        // recurrence, salience and decay.
        for field in ["skill_action", "pain", "importance", "pinned", "content"] {
            assert!(obs.get(field).is_none(), "{id} has no {field}");
        }
        kinds.push(obs["kind"].as_str().unwrap().to_owned());
    }
    assert_eq!(kinds, ["tool_output", "span"]);
}

#[test]
fn every_blob_is_named_by_an_observation() {
    let text = fs::read_to_string(fixtures().join("captures/OBSERVATIONS.jsonl")).unwrap();
    let named: Vec<String> = text
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["sha256"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    let root = fixtures().join("captures/blobs/sha256");
    let mut count = 0;
    for dir in fs::read_dir(&root).unwrap() {
        let dir = dir.unwrap().path();
        for f in fs::read_dir(&dir).unwrap() {
            let f = f.unwrap().path();
            let sha = format!(
                "{}{}",
                dir.file_name().unwrap().to_str().unwrap(),
                f.file_name().unwrap().to_str().unwrap()
            );
            assert!(named.contains(&sha), "orphan blob {sha}");
            count += 1;
        }
    }
    assert_eq!(count, named.len());
}

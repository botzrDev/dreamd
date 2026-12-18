//! DMD-101: the observation store, its blobs, redaction and forget.

use std::fs;

use tempfile::TempDir;

use super::*;

fn store() -> (TempDir, AgentRoot) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".agent")).unwrap();
    let root = AgentRoot::new(dir.path());
    (dir, root)
}

fn req(content: &[u8]) -> CaptureRequest {
    CaptureRequest {
        content: content.to_vec(),
        kind: "tool_output".into(),
        label: Some("cargo test".into()),
        source_harness: "claude-code".into(),
        truncated: None,
    }
}

fn now() -> DateTime<Utc> {
    "2026-12-17T02:00:00Z".parse().unwrap()
}

#[test]
fn a_capture_writes_one_blob_and_one_record() {
    let (_d, root) = store();
    let obs = capture(&root, req(b"test result: ok. 3 passed\n"), now()).unwrap();
    assert!(
        obs.id.starts_with("obs_") && obs.id.len() == 30,
        "{}",
        obs.id
    );
    assert_eq!(obs.sha256, sha256_hex(b"test result: ok. 3 passed\n"));
    assert_eq!(obs.bytes, 26);
    assert_eq!(obs.redactions, 0);
    assert_eq!(obs.label.as_deref(), Some("cargo test"));
    assert_eq!(
        fs::read(blob_path(&root, &obs.sha256)).unwrap(),
        b"test result: ok. 3 passed\n"
    );
    assert_eq!(read_observations(&root).unwrap(), vec![obs.clone()]);
    assert_eq!(verified_blob(&root, &obs).unwrap().len(), 26);
    // The directory ignores itself, for stores made before the root line.
    let ignore = fs::read_to_string(captures_dir(&root).join(".gitignore")).unwrap();
    assert!(ignore.lines().any(|l| l == "*"), "{ignore}");
}

#[test]
fn the_same_bytes_twice_share_one_blob() {
    let (_d, root) = store();
    let a = capture(&root, req(b"same\n"), now()).unwrap();
    let b = capture(&root, req(b"same\n"), now()).unwrap();
    assert_ne!(a.id, b.id);
    assert_eq!(a.sha256, b.sha256);
    let dir = blob_path(&root, &a.sha256).parent().unwrap().to_path_buf();
    assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    assert_eq!(read_observations(&root).unwrap().len(), 2);
}

#[test]
fn a_tampered_blob_is_rewritten_by_the_next_capture_and_never_verified() {
    let (_d, root) = store();
    let a = capture(&root, req(b"payload\n"), now()).unwrap();
    fs::write(blob_path(&root, &a.sha256), b"changed\n").unwrap();
    assert!(verified_blob(&root, &a).is_none());
    capture(&root, req(b"payload\n"), now()).unwrap();
    assert!(verified_blob(&root, &a).is_some());
}

#[test]
fn capture_refuses_what_it_cannot_store() {
    let (_d, root) = store();
    assert!(matches!(
        capture(&root, req(&[0xff, 0xfe, b'\n']), now()),
        Err(CaptureError::NotUtf8)
    ));
    let mut bad = req(b"x");
    bad.kind = "screenshot".into();
    assert!(matches!(
        capture(&root, bad, now()),
        Err(CaptureError::UnknownKind(_))
    ));
    let mut bad = req(b"x");
    bad.source_harness = " ".into();
    assert!(matches!(
        capture(&root, bad, now()),
        Err(CaptureError::NoHarness)
    ));
    assert!(!observations_jsonl(&root).exists(), "nothing was written");
}

/// One secret per shape the ticket names, plus the rest of the 14 patterns.
#[test]
fn capture_redacts_every_pattern_before_writing() {
    let secrets = [
        "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----",
        "https://deploy:hunter2hunter2@git.example.com/repo.git",
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
        "sk-ant-api03-abcdefghijklmnop",
        "sk-proj-abcdefghijklmnopqrstuvwx",
        "sk_live_abcdefghijklmnop",
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        "github_pat_11ABCDEFG0abcdefghijklmnop",
        "xoxb-1234567890-abcdefghij",
        "npm_abcdefghijklmnopqrstuvwx",
        "AIzaSyA-abcdefghijklmnopqrstuvwxyz0123",
        "AKIAIOSFODNN7EXAMPLE",
        "Authorization: Bearer 9f8e7d6c5b4a39281706f5e4d3c2b1a0",
        "DB_PASSWORD=correcthorsebattery",
    ];
    for secret in secrets {
        let (_d, root) = store();
        let body = format!("before\n{secret}\nafter\n");
        let obs = capture(&root, req(body.as_bytes()), now()).unwrap();
        assert!(obs.redactions >= 1, "{secret}: {obs:?}");
        let blob = fs::read_to_string(blob_path(&root, &obs.sha256)).unwrap();
        assert!(blob.contains("[REDACTED]"), "{secret}: {blob}");
        assert_eq!(obs.sha256, sha256_hex(blob.as_bytes()));
        // No file under captures/ holds the original bytes.
        for path in walk(&captures_dir(&root)) {
            let bytes = fs::read(&path).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            for piece in ["hunter2hunter2", "correcthorsebattery", "MIIEowIBAAKCAQEA"] {
                assert!(!text.contains(piece), "{} holds {piece}", path.display());
            }
        }
    }
}

#[test]
fn the_label_is_redacted_and_cut() {
    let (_d, root) = store();
    let mut r = req(b"out\n");
    r.label = Some(format!(
        "curl -H 'Authorization: Bearer 9f8e7d6c5b4a39281706f5e4d3c2b1a0' {}",
        "é".repeat(200)
    ));
    let obs = capture(&root, r, now()).unwrap();
    let label = obs.label.unwrap();
    assert!(!label.contains("9f8e7d6c5b4a"), "{label}");
    assert!(label.len() <= MAX_LABEL_BYTES, "{}", label.len());
    assert_eq!(obs.redactions, 1);
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[test]
fn twenty_parallel_captures_all_land() {
    let (_d, root) = store();
    let handles: Vec<_> = (0..20)
        .map(|i| {
            let root = root.clone();
            std::thread::spawn(move || {
                capture(&root, req(format!("output {i}\n").as_bytes()), now()).unwrap()
            })
        })
        .collect();
    let mut ids: Vec<String> = handles.into_iter().map(|h| h.join().unwrap().id).collect();
    ids.sort();
    let mut stored: Vec<String> = read_observations(&root)
        .unwrap()
        .into_iter()
        .map(|o| o.id)
        .collect();
    stored.sort();
    assert_eq!(stored, ids);
    assert_eq!(stored.len(), 20);
}

#[test]
fn chunks_are_line_aligned_and_cover_the_text() {
    let line = "x".repeat(99) + "\n"; // 100 bytes
    let text = line.repeat(100); // 10,000 bytes, 100 lines
    let c = chunks(&text);
    assert_eq!(
        c.iter().map(|c| c.lines.as_str()).collect::<Vec<_>>(),
        ["1-40", "41-80", "81-100"]
    );
    assert!(c.iter().all(|c| c.text.len() <= CHUNK_BYTES));
    assert_eq!(c.iter().map(|c| c.text).collect::<String>(), text);
}

#[test]
fn a_long_line_is_cut_at_char_boundaries() {
    let text = format!("head\n{}\ntail", "é".repeat(5000)); // line 2 is 10,001 bytes
    let c = chunks(&text);
    let lines: Vec<&str> = c.iter().map(|c| c.lines.as_str()).collect();
    assert_eq!(lines, ["1-1", "2-2", "2-2", "2-2", "3-3"]);
    assert!(c.iter().all(|c| c.text.len() <= CHUNK_BYTES));
    assert_eq!(c.iter().map(|c| c.text).collect::<String>(), text);
    assert!(chunks("").is_empty());
}

#[test]
fn forget_removes_the_record_and_an_unshared_blob() {
    let (_d, root) = store();
    let a = capture(&root, req(b"one\n"), now()).unwrap();
    let b = capture(&root, req(b"two\n"), now()).unwrap();
    // A line another writer added that this reader cannot parse stays.
    let mut f = fs::OpenOptions::new()
        .append(true)
        .open(observations_jsonl(&root))
        .unwrap();
    f.write_all(b"{\"not\":\"an observation\"}\n").unwrap();

    let dry = forget(&root, &a.id, true).unwrap();
    assert!(dry.removed);
    assert_eq!(dry.blob, Some(BlobFate::Deleted));
    assert!(
        blob_path(&root, &a.sha256).exists(),
        "dry run writes nothing"
    );
    assert_eq!(read_observations(&root).unwrap().len(), 2);

    let out = forget(&root, &a.id, false).unwrap();
    assert_eq!(out.blob, Some(BlobFate::Deleted));
    assert!(!blob_path(&root, &a.sha256).exists());
    assert_eq!(read_observations(&root).unwrap(), vec![b.clone()]);
    let raw = fs::read_to_string(observations_jsonl(&root)).unwrap();
    assert!(raw.contains(r#"{"not":"an observation"}"#), "{raw}");

    let again = forget(&root, &a.id, false).unwrap();
    assert!(!again.removed);
}

#[test]
fn forget_keeps_a_blob_another_record_names() {
    let (_d, root) = store();
    let a = capture(&root, req(b"same\n"), now()).unwrap();
    let b = capture(&root, req(b"same\n"), now()).unwrap();
    let out = forget(&root, &a.id, false).unwrap();
    assert_eq!(out.blob, Some(BlobFate::Shared));
    assert!(verified_blob(&root, &b).is_some());
    let out = forget(&root, &b.id, false).unwrap();
    assert_eq!(out.blob, Some(BlobFate::Deleted));
    assert!(!blob_path(&root, &a.sha256).exists());
}

#[test]
fn forget_reports_a_blob_already_gone() {
    let (_d, root) = store();
    let a = capture(&root, req(b"gone\n"), now()).unwrap();
    fs::remove_file(blob_path(&root, &a.sha256)).unwrap();
    assert_eq!(
        forget(&root, &a.id, false).unwrap().blob,
        Some(BlobFate::Missing)
    );
}

// DMD-262: a record says when its bytes are only part of the output.

#[test]
fn a_whole_capture_has_no_truncated_key() {
    let (_d, root) = store();
    let obs = capture(&root, req(b"whole\n"), now()).unwrap();
    assert_eq!(obs.truncated, None);
    let line = fs::read_to_string(observations_jsonl(&root)).unwrap();
    assert!(!line.contains("truncated"), "{line}");
}

#[test]
fn a_truncated_capture_keeps_its_mark_on_the_record() {
    let (_d, root) = store();
    let mut r = req(b"head of a long output\n");
    r.truncated = Some(Truncated {
        by: "claude-code".into(),
        original_bytes: Some(36_900),
    });
    let obs = capture(&root, r, now()).unwrap();
    let line = fs::read_to_string(observations_jsonl(&root)).unwrap();
    assert!(
        line.contains(r#""truncated":{"by":"claude-code","original_bytes":36900}"#),
        "{line}"
    );
    assert_eq!(read_observations(&root).unwrap(), vec![obs.clone()]);
    assert_eq!(obs.truncated.unwrap().original_bytes, Some(36_900));
}

#[test]
fn an_empty_truncated_by_is_refused() {
    let (_d, root) = store();
    let mut r = req(b"x\n");
    r.truncated = Some(Truncated {
        by: " ".into(),
        original_bytes: None,
    });
    assert!(matches!(
        capture(&root, r, now()),
        Err(CaptureError::NoTruncatedBy)
    ));
    assert!(!observations_jsonl(&root).exists());
}

#[test]
fn a_record_without_the_key_still_parses() {
    let line = br#"{"schema_version":"1.0.0","id":"obs_01KCQ7Z5R0000000000000000","timestamp":"2026-12-17T02:00:00Z","source_harness":"claude-code","kind":"tool_output","sha256":"00","bytes":1,"redactions":0}"#;
    let obs: Observation = serde_json::from_slice(line).unwrap();
    assert_eq!(obs.truncated, None);
}

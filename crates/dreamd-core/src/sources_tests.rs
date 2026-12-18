//! DMD-11: tiers computed at recall from `x_source` pointers.

use std::fs;
use std::path::Path;

use dreamd_protocol::{AgentLearning, EventId, SourcePointer};
use git2::{Repository, Signature};
use tempfile::TempDir;

use super::*;

const SERVER_RS: &str = "use std::net::SocketAddr;\n\npub fn addr() -> SocketAddr {\n    // The dev server port.\n    SocketAddr::from(([127, 0, 0, 1], 8081))\n}\n";
const PATH: &str = "src/server.rs";

fn eid(c: char) -> EventId {
    EventId::parse(&format!("evt_{}", c.to_string().repeat(26))).unwrap()
}

fn learning(c: char, content: &str, x_source: Option<SourcePointer>) -> AgentLearning {
    AgentLearning {
        x_source: x_source.map(Box::new),
        schema_version: "1.0.0".to_owned(),
        id: eid(c),
        timestamp: chrono::Utc::now(),
        pain: 5.0,
        importance: 5.0,
        pinned: false,
        skill_action: "rust::http::port".to_owned(),
        source_harness: "test".to_owned(),
        content: content.to_owned(),
    }
}

/// A project with a git repository and one commit holding `src/server.rs`.
/// Returns the store and the commit id.
fn project() -> (TempDir, AgentRoot, String) {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join(PATH), SERVER_RS).unwrap();
    let oid = commit_all(&repo, "server");
    let root = AgentRoot::new(dir.path());
    fs::create_dir_all(root.episodic_dir()).unwrap();
    (dir, root, oid.to_string())
}

fn commit_all(repo: &Repository, msg: &str) -> git2::Oid {
    let mut index = repo.index().unwrap();
    index
        .add_all(["src"].iter(), git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = Signature::now("t", "t@example.invalid").unwrap();
    let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
    let parents: Vec<&git2::Commit> = parent.iter().collect();
    repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, &parents)
        .unwrap()
}

fn code(commit: &str, path: &str, lines: &str, sha256: &str) -> SourcePointer {
    SourcePointer::Code {
        commit: commit.to_owned(),
        path: path.to_owned(),
        lines: lines.to_owned(),
        sha256: sha256.to_owned(),
    }
}

/// The SHA-256 of lines 4-5 of `SERVER_RS`.
fn span_sha() -> String {
    sha256_hex(span(SERVER_RS.as_bytes(), (4, 5)).unwrap())
}

fn write_log(root: &AgentRoot, rows: &[AgentLearning]) {
    let mut out = String::new();
    for r in rows {
        out.push_str(&serde_json::to_string(r).unwrap());
        out.push('\n');
    }
    fs::write(root.episodic_jsonl(), out).unwrap();
}

fn tier(root: &AgentRoot, id: &str) -> Tier {
    SourceIndex::load(root).unwrap().resolve([id])[0].tier
}

#[test]
fn a_valid_code_pointer_is_cited_and_returned() {
    let (_d, root, commit) = project();
    let p = code(&commit, PATH, "4-5", &span_sha());
    write_log(&root, &[learning('A', "port 8081", Some(p.clone()))]);
    let got = SourceIndex::load(&root)
        .unwrap()
        .resolve([eid('A').as_str()]);
    assert_eq!(
        got,
        vec![Resolved {
            truncated: None,
            tier: Tier::Cited,
            pointer: Some(p)
        }]
    );
}

/// CITED checks the span, not the claim (SPEC v0.3 "What a tier proves").
#[test]
fn a_note_that_contradicts_its_span_is_still_cited() {
    let (_d, root, commit) = project();
    let p = code(&commit, PATH, "4-5", &span_sha());
    write_log(
        &root,
        &[learning('A', "The dev server listens on 8080.", Some(p))],
    );
    assert_eq!(tier(&root, eid('A').as_str()), Tier::Cited);
}

#[test]
fn reported_cases() {
    let (_d, root, commit) = project();
    let missing_commit = "0123456789abcdef0123456789abcdef01234567";
    write_log(
        &root,
        &[
            learning('A', "no pointer", None),
            learning(
                'B',
                "wrong hash",
                Some(code(&commit, PATH, "4-5", &"0".repeat(64))),
            ),
            learning(
                'C',
                "other span",
                Some(code(&commit, PATH, "4-4", &span_sha())),
            ),
            learning(
                'D',
                "no such path",
                Some(code(&commit, "src/gone.rs", "4-5", &span_sha())),
            ),
            learning(
                'E',
                "past the end",
                Some(code(&commit, PATH, "4-99", &span_sha())),
            ),
            learning(
                'F',
                "missing commit, HEAD differs",
                Some(code(missing_commit, PATH, "1-1", &span_sha())),
            ),
        ],
    );
    let index = SourceIndex::load(&root).unwrap();
    let ids: Vec<EventId> = "ABCDEF".chars().map(eid).collect();
    for (id, r) in ids
        .iter()
        .zip(index.resolve(ids.iter().map(EventId::as_str)))
    {
        assert_eq!(r.tier, Tier::Reported, "{id}");
    }
    // An id the store does not hold (forgotten) reads REPORTED.
    assert_eq!(tier(&root, eid('Z').as_str()), Tier::Reported);
}

#[test]
fn a_lesson_is_inferred() {
    let (_d, root, _) = project();
    write_log(&root, &[]);
    let id = format!("lsn_{}", eid('A'));
    assert_eq!(
        SourceIndex::load(&root).unwrap().resolve([id.as_str()])[0],
        Resolved {
            truncated: None,
            tier: Tier::Inferred,
            pointer: None
        }
    );
}

#[test]
fn a_store_outside_git_resolves_no_code_pointer() {
    let dir = TempDir::new().unwrap();
    let root = AgentRoot::new(dir.path());
    fs::create_dir_all(root.episodic_dir()).unwrap();
    let p = code(&"a".repeat(40), PATH, "4-5", &span_sha());
    write_log(&root, &[learning('A', "x", Some(p))]);
    assert_eq!(tier(&root, eid('A').as_str()), Tier::Reported);
}

/// A commit that existed at append and is gone at recall (a squash-merged
/// branch deleted and collected): the same span at `HEAD` still cites; a
/// changed span at `HEAD` does not.
#[test]
fn a_gone_commit_falls_back_to_head() {
    let (dir, root, _) = project();
    let repo = Repository::open(dir.path()).unwrap();
    // A side commit, its object then removed from the repository.
    let base = repo.head().unwrap().peel_to_commit().unwrap();
    fs::write(dir.path().join("src/other.rs"), "fn x() {}\n").unwrap();
    let side = commit_all(&repo, "side");
    repo.reset(base.as_object(), git2::ResetType::Hard, None)
        .unwrap();
    let hex = side.to_string();
    let loose = dir
        .path()
        .join(".git/objects")
        .join(&hex[..2])
        .join(&hex[2..]);
    fs::remove_file(&loose).unwrap();
    assert!(
        Repository::open(dir.path())
            .unwrap()
            .find_commit(side)
            .is_err(),
        "the commit is gone"
    );

    let p = code(&hex, PATH, "4-5", &span_sha());
    write_log(&root, &[learning('A', "port", Some(p))]);
    assert_eq!(tier(&root, eid('A').as_str()), Tier::Cited);

    // HEAD moves on and changes those lines: the gone commit no longer cites.
    fs::write(dir.path().join(PATH), SERVER_RS.replace("8081", "9090")).unwrap();
    commit_all(&repo, "change port");
    assert_eq!(tier(&root, eid('A').as_str()), Tier::Reported);
}

/// A present commit is checked by itself: a later HEAD never rescues a span
/// that does not match at the commit the pointer names.
#[test]
fn a_present_commit_is_not_checked_against_head() {
    let (dir, root, first) = project();
    let repo = Repository::open(dir.path()).unwrap();
    fs::write(dir.path().join(PATH), SERVER_RS.replace("8081", "9090")).unwrap();
    commit_all(&repo, "change port");
    let head_sha = sha256_hex(span(SERVER_RS.replace("8081", "9090").as_bytes(), (4, 5)).unwrap());
    write_log(
        &root,
        &[learning(
            'A',
            "port",
            Some(code(&first, PATH, "4-5", &head_sha)),
        )],
    );
    assert_eq!(tier(&root, eid('A').as_str()), Tier::Reported);
}

#[test]
fn blob_pointers_resolve_against_the_local_store() {
    let (_d, root, _) = project();
    let bytes = b"line one\nline two\nline three\n";
    let sha = sha256_hex(bytes);
    let dir = blobs_dir(&root).join("sha256").join(&sha[..2]);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(&sha[2..]), bytes).unwrap();
    let blob = |lines: Option<&str>, sha: &str| SourcePointer::Blob {
        sha256: sha.to_owned(),
        lines: lines.map(str::to_owned),
    };
    write_log(
        &root,
        &[
            learning('A', "whole", Some(blob(None, &sha))),
            learning('B', "span", Some(blob(Some("2-3"), &sha))),
            learning('C', "past the end", Some(blob(Some("2-4"), &sha))),
            learning('D', "missing", Some(blob(None, &"1".repeat(64)))),
        ],
    );
    let index = SourceIndex::load(&root).unwrap();
    let ids: Vec<EventId> = "ABCD".chars().map(eid).collect();
    let tiers: Vec<Tier> = index
        .resolve(ids.iter().map(EventId::as_str))
        .into_iter()
        .map(|r| r.tier)
        .collect();
    assert_eq!(
        tiers,
        [Tier::Cited, Tier::Cited, Tier::Reported, Tier::Reported]
    );
    // A blob whose bytes no longer hash to its name does not resolve.
    fs::write(dir.join(&sha[2..]), b"changed\n").unwrap();
    assert_eq!(tier(&root, eid('A').as_str()), Tier::Reported);
}

#[test]
fn an_archived_events_pointer_is_found() {
    let (_d, root, commit) = project();
    write_log(&root, &[]);
    fs::create_dir_all(root.snapshots_dir()).unwrap();
    let p = code(&commit, PATH, "4-5", &span_sha());
    let line = serde_json::to_string(&learning('A', "old", Some(p))).unwrap();
    fs::write(root.snapshot_file("2026-01-01"), format!("{line}\n")).unwrap();
    assert_eq!(tier(&root, eid('A').as_str()), Tier::Cited);
}

/// A line whose `x_source` is not a known pointer still loads (SPEC v0.3:
/// readers MUST NOT skip it) and reads REPORTED.
#[test]
fn a_malformed_stored_pointer_loads_and_reads_reported() {
    let (_d, root, _) = project();
    let good = serde_json::to_string(&learning('A', "x", None)).unwrap();
    let bad = good.replacen(
        "\"content\"",
        "\"x_source\":{\"kind\":\"url\",\"href\":\"x\"},\"content\"",
        1,
    );
    fs::write(root.episodic_jsonl(), format!("{bad}\n")).unwrap();
    let rows = crate::episodic::read_all(&root.episodic_jsonl()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].x_source, None);
    assert_eq!(tier(&root, eid('A').as_str()), Tier::Reported);
}

#[test]
fn span_keeps_terminators_and_a_last_line_without_one() {
    let crlf = b"a\r\nb\r\nc";
    assert_eq!(span(crlf, (1, 1)), Some(&b"a\r\n"[..]));
    assert_eq!(span(crlf, (2, 3)), Some(&b"b\r\nc"[..]));
    assert_eq!(span(crlf, (3, 3)), Some(&b"c"[..]));
    assert_eq!(span(crlf, (3, 4)), None);
    assert_eq!(span(b"a\n", (2, 2)), None);
    assert_eq!(span(b"", (1, 1)), None);
}

#[test]
fn the_fixture_pointer_hashes_as_the_spec_fixture_says() {
    // Same span rule as tests/fixtures/spec-v0.3 (lines 4-5 of server.rs).
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/spec-v0.3/source/server.rs");
    let bytes = fs::read(fixture).unwrap();
    assert_eq!(bytes, SERVER_RS.as_bytes());
    assert_eq!(
        sha256_hex(span(&bytes, (4, 5)).unwrap()),
        "baa238fa829dbfa6d0a2ed85567dc8f446e4e3b8f0b5ba4e44c0d06566e99757"
    );
}

#[test]
fn an_observation_hit_carries_its_truncated_mark() {
    use crate::captures::{capture, CaptureRequest, Truncated};
    let (_d, root, _) = project();
    let req = |content: &[u8], truncated: Option<Truncated>| CaptureRequest {
        content: content.to_vec(),
        kind: "tool_output".into(),
        label: None,
        source_harness: "claude-code".into(),
        truncated,
    };
    let cut = Truncated {
        by: "claude-code".into(),
        original_bytes: Some(36_900),
    };
    let now = "2026-12-17T02:00:00Z".parse().unwrap();
    let part = capture(&root, req(b"part\n", Some(cut.clone())), now).unwrap();
    let whole = capture(&root, req(b"whole\n", None), now).unwrap();
    let index = SourceIndex::load(&root).unwrap();
    let r = index.resolve_hits([
        (part.id.as_str(), Some("1-1")),
        (whole.id.as_str(), Some("1-1")),
    ]);
    assert_eq!(r[0].tier, Tier::Verbatim);
    assert_eq!(r[0].truncated, Some(cut));
    assert_eq!(r[1].tier, Tier::Verbatim);
    assert_eq!(r[1].truncated, None);
}

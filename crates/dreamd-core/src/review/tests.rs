//! DMD-129: the opt-in review of lessons.

use std::fs;

use chrono::{DateTime, Utc};

use super::*;
use crate::lessons::Lesson;

const AT: &str = "2026-12-08T00:00:00Z";

fn section(exemplar: &str, body: &str) -> LessonsFile {
    LessonsFile {
        last_updated: DateTime::<Utc>::from_timestamp(1_765_000_000, 0).unwrap(),
        prompt_version: "deterministic".into(),
        cluster_key: "rust::eh".into(),
        citations: vec![exemplar.into()],
        lessons: vec![Lesson {
            id: exemplar.into(),
            content: body.into(),
            pinned: false,
        }],
    }
}

fn candidate(exemplar: &str, body: &str, label: Label) -> Candidate {
    let s = section(exemplar, body);
    Candidate {
        lesson_id: lesson_id(&s).unwrap(),
        body_sha256: body_sha256(&s),
        section: s,
        label,
    }
}

/// The state after appending `lines`.
fn replay(lines: &[ReviewLine]) -> ReviewState {
    ReviewState::from_bytes(&appended(Vec::new(), lines).unwrap())
}

fn decisions(lines: &[ReviewLine]) -> Vec<&str> {
    lines.iter().map(|l| l.decision.as_str()).collect()
}

#[test]
fn a_candidate_at_or_above_the_threshold_is_promoted_and_below_it_is_held() {
    let state = ReviewState::default();
    let at_min = candidate("evt_a", "a", Label::Legacy);
    let above = candidate("evt_b", "b", Label::RegisteredClient);
    let below = candidate("evt_c", "c", Label::Unknown);
    let r = route(
        &state,
        &[at_min, above, below.clone()],
        Label::Legacy,
        AT,
        Some("cyc_1"),
    );
    assert_eq!(r.promoted, 2);
    assert_eq!(r.held, 1);
    assert_eq!(r.served.sections.len(), 2);
    assert_eq!(r.write, vec![(below.lesson_id.clone(), below.section)]);
    assert_eq!(
        decisions(&r.lines),
        ["promoted", "promoted", "held", "cycle"]
    );
    let held = &r.lines[2];
    assert_eq!(held.label.as_deref(), Some("unknown"));
    assert_eq!(held.rank, Some(0));
    assert_eq!(held.review_min.as_deref(), Some("legacy"));
    assert_eq!(held.min_rank, Some(10));
    assert_eq!(held.cycle_id.as_deref(), Some("cyc_1"));
    let summary = &r.lines[3];
    assert_eq!((summary.promoted, summary.held), (Some(2), Some(1)));
}

#[test]
fn a_promoted_lesson_is_recorded_again_only_when_its_body_or_label_changes() {
    let c = candidate("evt_a", "a", Label::Legacy);
    let first = route(
        &ReviewState::default(),
        std::slice::from_ref(&c),
        Label::Legacy,
        AT,
        None,
    );
    let state = replay(&first.lines);
    let again = route(&state, std::slice::from_ref(&c), Label::Legacy, AT, None);
    assert_eq!(decisions(&again.lines), ["cycle"]);
    let raised = candidate("evt_a", "a", Label::LocalUnverified);
    let changed = route(&state, &[raised], Label::Legacy, AT, None);
    assert_eq!(decisions(&changed.lines), ["promoted", "cycle"]);
}

#[test]
fn a_rising_label_never_releases_a_held_lesson() {
    let low = candidate("evt_a", "a", Label::Unknown);
    let first = route(&ReviewState::default(), &[low], Label::Legacy, AT, None);
    let state = replay(&first.lines);
    assert_eq!(state.open.len(), 1);

    let risen = candidate("evt_a", "a", Label::RegisteredClient);
    let next = route(
        &state,
        std::slice::from_ref(&risen),
        Label::Legacy,
        AT,
        None,
    );
    assert_eq!(decisions(&next.lines), ["label_changed", "cycle"]);
    assert!(next.served.sections.is_empty(), "still held");
    assert!(next.write.is_empty(), "the held file is not rewritten");
    assert_eq!(next.lines[0].label.as_deref(), Some("registered_client"));

    // The same label again logs nothing more.
    let state = replay(&[first.lines.clone(), next.lines].concat());
    assert_eq!(state.open["lsn_evt_a"].label, Label::RegisteredClient);
    assert_eq!(state.open["lsn_evt_a"].held_label, Label::Unknown);
    let again = route(&state, &[risen], Label::Legacy, AT, None);
    assert_eq!(decisions(&again.lines), ["cycle"]);
    assert_eq!(again.held, 1);
}

#[test]
fn a_new_body_for_a_held_lesson_supersedes_it_and_stays_held() {
    let first = route(
        &ReviewState::default(),
        &[candidate("evt_a", "old", Label::Unknown)],
        Label::Legacy,
        AT,
        None,
    );
    let state = replay(&first.lines);
    let edited = candidate("evt_a", "new", Label::Daemon);
    let next = route(
        &state,
        std::slice::from_ref(&edited),
        Label::Legacy,
        AT,
        None,
    );
    assert_eq!(decisions(&next.lines), ["superseded", "held", "cycle"]);
    assert_eq!(
        next.lines[0].body_sha256.as_deref(),
        Some(body_sha256(&section("evt_a", "old")).as_str())
    );
    assert!(next.served.sections.is_empty());
    assert_eq!(next.write.len(), 1);
    let state = replay(&[first.lines, next.lines].concat());
    assert_eq!(state.open["lsn_evt_a"].body_sha256, edited.body_sha256);
    assert_eq!(state.count("superseded"), 1);
}

#[test]
fn withdrawn_ends_the_hold_and_the_next_candidate_is_new() {
    let held = route(
        &ReviewState::default(),
        &[candidate("evt_a", "a", Label::Unknown)],
        Label::Legacy,
        AT,
        None,
    );
    let state = replay(&held.lines);
    let h = &state.open["lsn_evt_a"];
    let mut gone = ReviewLine::new(Decision::Withdrawn, AT).lesson(
        &h.lesson_id,
        &h.body_sha256,
        &h.cluster_key,
    );
    gone.source = Some("evt_a".into());
    let state = replay(&[held.lines, vec![gone]].concat());
    assert!(state.open.is_empty());
    assert_eq!(state.count("withdrawn"), 1);
    let r = route(
        &state,
        &[candidate("evt_a", "a", Label::Legacy)],
        Label::Legacy,
        AT,
        None,
    );
    assert_eq!(r.promoted, 1);
}

#[test]
fn the_body_hash_covers_the_text_not_the_time_or_citations() {
    let a = section("evt_a", "body");
    let mut later = a.clone();
    later.last_updated = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap();
    later.citations.push("evt_b".into());
    later.prompt_version = "v2".into();
    assert_eq!(body_sha256(&a), body_sha256(&later));
    let mut edited = a.clone();
    edited.lessons[0].content.push('!');
    assert_ne!(body_sha256(&a), body_sha256(&edited));
    assert_eq!(body_sha256(&a).len(), 64);
}

#[test]
fn the_state_skips_bad_lines_and_a_torn_tail_and_keeps_unknown_decisions() {
    let held = route(
        &ReviewState::default(),
        &[candidate("evt_a", "a", Label::Unknown)],
        Label::Legacy,
        AT,
        None,
    );
    let mut bytes = appended(Vec::new(), &held.lines).unwrap();
    bytes.extend_from_slice(b"not json\n");
    bytes.extend_from_slice(b"{\"schema_version\":\"review/1.9\",\"at\":\"x\",\"decision\":\"endorsed_by_robot\",\"lesson_id\":\"lsn_z\",\"extra\":1}\n");
    bytes.extend_from_slice(b"{\"schema_version\":\"review/1.0\",\"at");
    let state = ReviewState::from_bytes(&bytes);
    assert_eq!(state.corrupt_lines, vec![3]);
    assert_eq!(state.lines, 4);
    assert_eq!(state.count("endorsed_by_robot"), 1);
    assert_eq!(state.open.len(), 1);
    // Appending after a torn tail drops the fragment.
    let more = appended(bytes, &held.lines).unwrap();
    assert!(!String::from_utf8(more).unwrap().contains("\"at{"));
}

// ---- A real dream cycle and forget over a store -------------------------

const NOW_SEC: i64 = 1_747_137_600;

fn fixture_jsonl() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/dream-cycle-snapshot/AGENT_LEARNINGS.jsonl")
}

fn store() -> (tempfile::TempDir, AgentRoot) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = AgentRoot::new(dir.path());
    fs::create_dir_all(root.episodic_jsonl().parent().unwrap()).unwrap();
    fs::copy(fixture_jsonl(), root.episodic_jsonl()).expect("copy fixture");
    fs::create_dir_all(root.dreamd_dir()).unwrap();
    (dir, root)
}

fn config(root: &AgentRoot, text: &str) {
    fs::write(root.dreamd_dir().join("config.toml"), text).unwrap();
}

async fn cycle(root: &AgentRoot, now_sec: i64) {
    let lock = crate::writer_lock::WriterLock::acquire(root, crate::writer_lock::WriterKind::Dream)
        .expect("writer lock");
    crate::dream_cycle::run_filesystem_phases(
        root,
        lock.ledger(),
        now_sec,
        &crate::dream_cycle::cycle_date_from_now_sec(now_sec),
        true,
        false,
        false,
    )
    .await
    .expect("dream cycle");
}

fn held_files(root: &AgentRoot) -> Vec<String> {
    let mut names: Vec<String> = match fs::read_dir(root.held_dir()) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

/// Every file under `.agent/` except the stored roots, the redo-WAL state,
/// the autosnap objects and refs (named by the clock), as (path, bytes).
fn tree(root: &AgentRoot) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.agent_dir()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(root.agent_dir())
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if rel.starts_with(".dreamd/") && !rel.starts_with(".dreamd/provenance") {
                continue;
            }
            if rel == ".dreamd/provenance/roots.jsonl" || rel.contains("config.toml") {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push((rel, fs::read(&path).unwrap()));
            }
        }
    }
    out.sort();
    out
}

#[tokio::test]
async fn with_the_review_off_a_cycle_writes_the_same_bytes_as_with_no_config() {
    let (_a, plain) = store();
    let (_b, off) = store();
    config(&off, "[trust]\nreview = \"off\"\nreview_min = \"daemon\"\n");
    cycle(&plain, NOW_SEC).await;
    cycle(&off, NOW_SEC).await;
    assert!(plain.lessons_md().exists());
    assert_eq!(tree(&plain), tree(&off));
    assert!(!off.held_dir().exists());
    assert!(!off.provenance_review().exists());
}

#[tokio::test]
async fn with_the_review_on_an_unknown_lesson_is_held_and_withdrawn_by_a_forget() {
    let (_d, root) = store();
    config(&root, "[trust]\nreview = \"on\"\n");
    // The fixture was imported by hand: no label lines, so every source
    // reads `unknown`, below the default threshold `legacy`.
    cycle(&root, NOW_SEC).await;

    assert!(!root.lessons_md().exists(), "nothing promoted");
    let held = held_files(&root);
    assert_eq!(held.len(), 1, "{held:?}");
    let lid = held[0].trim_end_matches(".md").to_owned();
    let file = lessons::read_lessons_file(&root.held_dir().join(&held[0])).unwrap();
    assert_eq!(lesson_id(&file).as_deref(), Some(lid.as_str()));

    let state = read_state(&root).unwrap();
    assert_eq!(state.open.len(), 1);
    assert_eq!(state.open[&lid].label, Label::Unknown);
    assert_eq!(state.open[&lid].review_min, Label::Legacy);
    let last = state.last_cycle.clone().unwrap();
    assert_eq!((last.promoted, last.held), (0, 1));
    assert!(last.cycle_id.unwrap().starts_with("cyc_"));

    // The stored root covers the review lines.
    let roots = provenance::verify_roots(&root).unwrap();
    assert!(roots.is_ok(), "{roots:?}");
    let covered = roots.last.unwrap();
    assert_eq!(covered.schema_version, provenance::ROOT_SCHEMA_VERSION);
    assert_eq!(covered.review_lines, Some(state.lines));

    // The events now read `legacy`: the next cycle keeps the hold and logs
    // label_changed. A rising label never releases it.
    labels::migrate_to_legacy(&root, NOW_SEC + 60, false).unwrap();
    cycle(&root, NOW_SEC + 120).await;
    assert!(!root.lessons_md().exists(), "still held");
    let state = read_state(&root).unwrap();
    assert_eq!(state.count("label_changed"), 1);
    assert_eq!(state.open[&lid].label, Label::Legacy);
    assert_eq!(held_files(&root), held);

    // Forgetting a source withdraws it and removes the held file.
    let source = file.citations[0].clone();
    {
        let lock =
            crate::writer_lock::WriterLock::acquire(&root, crate::writer_lock::WriterKind::Forget)
                .unwrap();
        crate::forget::cascade(
            &root,
            lock.ledger(),
            &dreamd_protocol::EventId::parse(&source).unwrap(),
            NOW_SEC + 180,
        )
        .unwrap();
    }
    assert!(held_files(&root).is_empty());
    let state = read_state(&root).unwrap();
    assert!(state.open.is_empty());
    assert_eq!(state.count("withdrawn"), 1);
    assert!(provenance::verify_roots(&root).unwrap().is_ok());
}

#[tokio::test]
async fn with_the_review_on_a_legacy_lesson_is_promoted_and_recorded() {
    let (_d, root) = store();
    config(&root, "[trust]\nreview = \"on\"\n");
    labels::migrate_to_legacy(&root, NOW_SEC - 60, false).unwrap();
    cycle(&root, NOW_SEC).await;
    assert!(root.lessons_md().exists());
    assert!(held_files(&root).is_empty());
    let state = read_state(&root).unwrap();
    assert_eq!(state.count("promoted"), 1);
    let last = state.last_cycle.unwrap();
    assert_eq!((last.promoted, last.held), (1, 0));

    // A higher threshold holds the same lesson on the next cycle.
    config(
        &root,
        "[trust]\nreview = \"on\"\nreview_min = \"registered_client\"\n",
    );
    cycle(&root, NOW_SEC + 60).await;
    assert!(!root.lessons_md().exists(), "retired from LESSONS.md");
    assert_eq!(held_files(&root).len(), 1);
}

// ---- Release and reject (DMD-129 part 2) ---------------------------------

fn test_key() -> crate::signing::ProvenanceKey {
    crate::signing::ProvenanceKey::from_seed([7u8; 32])
}

fn held_of(c: &Candidate) -> Held {
    Held {
        lesson_id: c.lesson_id.clone(),
        body_sha256: c.body_sha256.clone(),
        cluster_key: c.section.cluster_key.clone(),
        at: AT.into(),
        held_label: c.label,
        label: c.label,
        review_min: Label::Legacy,
    }
}

/// The file after the held lines for `c`, then one decision line.
fn with_decision(
    c: &Candidate,
    decision: Decision,
    key: Option<&crate::signing::ProvenanceKey>,
) -> Vec<u8> {
    let first = route(
        &ReviewState::default(),
        std::slice::from_ref(c),
        Label::Legacy,
        AT,
        None,
    );
    let prior = appended(Vec::new(), &first.lines).unwrap();
    let line = decision_line(
        decision,
        &held_of(c),
        c.label,
        Label::Legacy,
        "checked by hand",
        AT,
        key,
    )
    .unwrap();
    appended_raw(prior, &line)
}

#[test]
fn a_release_endorses_that_exact_body_and_a_new_body_is_held_again() {
    let c = candidate("evt_a", "a", Label::Unknown);
    let key = test_key();
    let bytes = with_decision(&c, Decision::Released, Some(&key));
    let state = ReviewState::from_bytes(&bytes);
    assert!(state.open.is_empty(), "the release ends the hold");
    assert!(state.unsigned_releases.is_empty());
    assert!(state
        .endorsed
        .contains(&(c.lesson_id.clone(), c.body_sha256.clone())));
    assert_eq!(state.count("released"), 1);

    // The released line carries the reason and verifies.
    let last = bytes.split(|b| *b == b'\n').rev().nth(1).unwrap();
    assert!(matches!(
        crate::signing::check_object(last),
        crate::signing::Check::Valid { .. }
    ));
    let line: ReviewLine = serde_json::from_slice(last).unwrap();
    assert_eq!(line.reason.as_deref(), Some("checked by hand"));
    assert_eq!(
        line.label.as_deref(),
        Some("unknown"),
        "the label is not changed"
    );

    // The same body below the threshold is promoted on the next cycle.
    let next = route(&state, std::slice::from_ref(&c), Label::Legacy, AT, None);
    assert_eq!(next.promoted, 1);
    assert_eq!(next.held, 0);
    assert_eq!(next.served.sections.len(), 1);

    // Any edit to the body voids the endorsement: held again.
    let edited = candidate("evt_a", "a, edited", Label::Unknown);
    let next = route(&state, &[edited], Label::Legacy, AT, None);
    assert_eq!((next.promoted, next.held), (0, 1));
    assert_eq!(decisions(&next.lines), ["held", "cycle"]);
}

#[test]
fn an_unsigned_or_edited_release_endorses_nothing() {
    let c = candidate("evt_a", "a", Label::Unknown);
    let unsigned = with_decision(&c, Decision::Released, None);
    let state = ReviewState::from_bytes(&unsigned);
    assert!(state.endorsed.is_empty());
    assert_eq!(state.unsigned_releases, vec![3]);
    let next = route(&state, std::slice::from_ref(&c), Label::Legacy, AT, None);
    assert_eq!((next.promoted, next.held), (0, 1), "held again");

    let signed = with_decision(&c, Decision::Released, Some(&test_key()));
    let text = String::from_utf8(signed)
        .unwrap()
        .replace("checked by hand", "checked by me");
    let state = ReviewState::from_bytes(text.as_bytes());
    assert!(state.endorsed.is_empty());
    assert_eq!(state.unsigned_releases, vec![3]);
}

#[test]
fn a_rejection_is_final_for_that_body_and_a_new_body_is_a_new_candidate() {
    let c = candidate("evt_a", "a", Label::Unknown);
    let state = ReviewState::from_bytes(&with_decision(&c, Decision::Rejected, None));
    assert!(state.open.is_empty());
    assert_eq!(state.count("rejected"), 1);

    let next = route(&state, std::slice::from_ref(&c), Label::Legacy, AT, None);
    assert_eq!((next.promoted, next.held, next.rejected), (0, 0, 1));
    assert!(next.served.sections.is_empty());
    assert!(next.write.is_empty(), "not held again");
    assert_eq!(decisions(&next.lines), ["cycle"]);

    // Even at a label above the threshold, that body stays out.
    let high = candidate("evt_a", "a", Label::Daemon);
    let next = route(&state, &[high], Label::Legacy, AT, None);
    assert_eq!(next.rejected, 1);

    let edited = candidate("evt_a", "b", Label::Unknown);
    let next = route(&state, &[edited], Label::Legacy, AT, None);
    assert_eq!(next.held, 1);
}

fn release_now(root: &AgentRoot, id: &str, now_sec: i64) -> Result<Decided, ReviewError> {
    let lock =
        crate::writer_lock::WriterLock::acquire(root, crate::writer_lock::WriterKind::Review)
            .unwrap();
    release(
        root,
        lock.ledger(),
        &test_key(),
        id,
        "read it, it is right",
        now_sec,
    )
}

fn reject_now(root: &AgentRoot, id: &str, now_sec: i64) -> Result<Decided, ReviewError> {
    let lock =
        crate::writer_lock::WriterLock::acquire(root, crate::writer_lock::WriterKind::Review)
            .unwrap();
    reject(
        root,
        lock.ledger(),
        Some(&test_key()),
        id,
        "wrong advice",
        now_sec,
    )
}

async fn held_store() -> (tempfile::TempDir, AgentRoot, String) {
    let (dir, root) = store();
    config(&root, "[trust]\nreview = \"on\"\n");
    cycle(&root, NOW_SEC).await;
    let held = held_files(&root);
    assert_eq!(held.len(), 1);
    let lid = held[0].trim_end_matches(".md").to_owned();
    (dir, root, lid)
}

#[tokio::test]
async fn a_released_lesson_is_promoted_and_stays_promoted_on_the_next_cycle() {
    let (_d, root, lid) = held_store().await;
    let held_bytes = fs::read(held_path(&root, &lid)).unwrap();

    // The id works without its prefix too.
    let decided = release_now(&root, lid.trim_start_matches("lsn_"), NOW_SEC + 60).unwrap();
    assert_eq!(decided.lesson_id, lid);
    assert_eq!(decided.label, Label::Unknown);
    assert!(decided.key_id.is_some());

    assert_eq!(
        fs::read(root.lessons_md()).unwrap(),
        held_bytes,
        "the held section, as held"
    );
    assert!(held_files(&root).is_empty());
    let state = read_state(&root).unwrap();
    assert!(state.open.is_empty());
    assert_eq!(state.endorsed.len(), 1);
    assert!(state.unsigned_releases.is_empty());
    assert!(provenance::verify_roots(&root).unwrap().is_ok());
    let history = fs::read_to_string(crate::report::history_path(&root)).unwrap();
    assert!(
        history.lines().last().unwrap().contains("\"started\""),
        "{history}"
    );

    // The next cycle writes the same body: promoted, not held again.
    cycle(&root, NOW_SEC + 120).await;
    assert!(root.lessons_md().exists());
    assert!(held_files(&root).is_empty());
    let state = read_state(&root).unwrap();
    assert_eq!(state.count("held"), 1);
    let last = state.last_cycle.unwrap();
    assert_eq!((last.promoted, last.held), (1, 0));
}

#[tokio::test]
async fn a_rejected_lesson_is_neither_promoted_nor_held_again() {
    let (_d, root, lid) = held_store().await;
    let decided = reject_now(&root, &lid, NOW_SEC + 60).unwrap();
    assert_eq!(decided.lesson_id, lid);
    assert!(held_files(&root).is_empty());
    assert!(!root.lessons_md().exists());

    cycle(&root, NOW_SEC + 120).await;
    assert!(!root.lessons_md().exists());
    assert!(held_files(&root).is_empty());
    let state = read_state(&root).unwrap();
    assert_eq!(state.count("held"), 1);
    assert_eq!(state.count("rejected"), 1);
    assert!(provenance::verify_roots(&root).unwrap().is_ok());
}

#[tokio::test]
async fn a_release_writes_nothing_for_an_unknown_id_or_an_edited_held_file() {
    let (_d, root, lid) = held_store().await;
    let before = tree(&root);
    assert!(matches!(
        release_now(&root, "lsn_evt_nope", NOW_SEC + 60),
        Err(ReviewError::NotHeld(_))
    ));
    assert_eq!(tree(&root), before);

    let path = held_path(&root, &lid);
    let edited = fs::read_to_string(&path).unwrap().replace(
        "\n<!-- /dreamd:lesson -->",
        " (edited)\n<!-- /dreamd:lesson -->",
    );
    fs::write(&path, &edited).unwrap();
    let before = tree(&root);
    assert!(matches!(
        release_now(&root, &lid, NOW_SEC + 60),
        Err(ReviewError::HeldFileChanged { .. })
    ));
    assert_eq!(tree(&root), before);
    assert!(!root.lessons_md().exists());
}

#[tokio::test]
async fn withheld_counts_open_holds_only_while_the_review_is_on_or_a_lesson_is_held() {
    let (_d, root) = store();
    assert_eq!(withheld(&root), None, "never switched on");
    config(&root, "[trust]\nreview = \"on\"\n");
    assert_eq!(
        withheld(&root),
        Some(Withheld {
            count: 0,
            reason: WITHHELD_REASON.into()
        })
    );
    cycle(&root, NOW_SEC).await;
    assert_eq!(withheld(&root).map(|w| w.count), Some(1));
    config(&root, "[trust]\nreview = \"off\"\n");
    assert_eq!(
        withheld(&root).map(|w| w.count),
        Some(1),
        "still not served"
    );
    let lid = held_files(&root)[0].trim_end_matches(".md").to_owned();
    reject_now(&root, &lid, NOW_SEC + 60).unwrap();
    assert_eq!(withheld(&root), None, "off and nothing held");
}

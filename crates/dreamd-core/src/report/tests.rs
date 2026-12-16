use super::*;

use dreamd_protocol::EventId;

use crate::test_support::{unique_tmpdir, DirGuard};

const DAY: i64 = 86_400;
/// 2027-01-01T00:00:00Z.
const BASE: i64 = 1_798_761_600;

fn at(day: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(BASE + day * DAY, 0).unwrap()
}

fn eid(n: u32) -> EventId {
    EventId::parse(&format!("evt_01ARZ3NDEKTSV4RRFFQ69G{n:04}")).unwrap()
}

fn event(n: u32, key: &str, day: i64, pain: f32, harness: &str) -> AgentLearning {
    AgentLearning {
        x_source: None,
        schema_version: "1.0.0".to_string(),
        id: eid(n),
        timestamp: at(day),
        pain,
        importance: 5.0,
        pinned: false,
        skill_action: key.to_string(),
        source_harness: harness.to_string(),
        content: format!("secret content number {n} about {key}"),
    }
}

/// `count` events in `key`, spread evenly over `[from, to)` days.
fn spread(next: &mut u32, key: &str, from: i64, to: i64, count: i64) -> Vec<AgentLearning> {
    (0..count)
        .map(|i| {
            *next += 1;
            let day = from + (to - from) * i / count.max(1);
            event(*next, key, day, 5.0, "claude-code")
        })
        .collect()
}

fn mark(day: i64, key: &str, change: Change) -> Mark {
    Mark {
        at: at(day),
        cluster_key: key.to_string(),
        change,
        source: HistorySource::LessonsFile,
    }
}

/// The known fixture: two lesson clusters, two comparison clusters, one
/// live promoted cluster with no history.
///
/// - `rust::clippy`: lesson from day 0, 12 events before (3/wk), 4 after (1/wk).
/// - `sql::migrations`: lesson from day 14, ended day 35 (21 days exposed);
///   10 before (2.5/wk), 4.5/wk would be 6 in 21 days: 4.5 -> use 6 events
///   after in the exposure and 3 more after it ends that must not count.
/// - `go::fmt` and `ts::types`: promoted, never taught.
fn fixture() -> Inputs {
    let mut n = 0;
    let mut events = Vec::new();
    events.extend(spread(&mut n, "rust::clippy", -28, 0, 12));
    events.extend(spread(&mut n, "rust::clippy::needless_borrow", 0, 28, 4));
    events.extend(spread(&mut n, "sql::migrations", -14, 14, 10));
    events.extend(spread(&mut n, "sql::migrations", 14, 35, 6));
    events.extend(spread(&mut n, "sql::migrations", 35, 40, 3));
    events.extend(spread(&mut n, "go::fmt", -28, 0, 8));
    events.extend(spread(&mut n, "go::fmt", 0, 28, 6));
    events.extend(spread(&mut n, "ts::types", -28, 0, 4));
    events.extend(spread(&mut n, "ts::types", 0, 28, 4));
    // Not in any cluster: `rust::clippyx` is not under `rust::clippy`.
    events.extend(spread(&mut n, "rust::clippyx", 0, 28, 9));
    let marks = vec![
        mark(0, "rust::clippy", Change::Started),
        mark(0, "rust::clippy", Change::Promoted),
        mark(0, "go::fmt", Change::Promoted),
        mark(0, "ts::types", Change::Promoted),
        mark(14, "rust::clippy", Change::Ended),
        mark(14, "sql::migrations", Change::Started),
        mark(35, "sql::migrations", Change::Ended),
        mark(35, "rust::clippy", Change::Started),
    ];
    Inputs {
        events,
        marks,
        current_lessons: ["rust::clippy".to_string()].into(),
        current_promoted: ["go::fmt", "py::imports"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        now: at(60),
        project: Some("api-server".to_string()),
        holdout: None,
    }
}

#[test]
fn history_lines_write_on_change_only() {
    let none = BTreeSet::new();
    let set = |keys: &[&str]| -> BTreeSet<String> { keys.iter().map(|k| k.to_string()).collect() };
    let t = at(0);
    assert!(history_lines(&set(&["a"]), &set(&["a"]), &none, &none, t).is_empty());
    assert!(history_lines(&none, &none, &none, &none, t).is_empty());

    let lines = history_lines(&set(&["a"]), &set(&["b"]), &none, &none, t);
    let got: Vec<_> = lines
        .iter()
        .map(|l| (l.cluster_key.as_str(), l.change))
        .collect();
    assert_eq!(got, vec![("a", Change::Ended), ("b", Change::Started)]);

    // DMD-145: a lesson is a set of clusters. A cluster that keeps its lesson
    // writes nothing; one that loses it ends; one that gains it starts.
    let lines = history_lines(&set(&["a", "b"]), &set(&["b", "c", "d"]), &none, &none, t);
    let got: Vec<_> = lines
        .iter()
        .map(|l| (l.cluster_key.as_str(), l.change))
        .collect();
    assert_eq!(
        got,
        vec![
            ("a", Change::Ended),
            ("c", Change::Started),
            ("d", Change::Started)
        ]
    );

    let prior: BTreeSet<String> = ["x".to_string()].into();
    let next: BTreeSet<String> = ["x".to_string(), "y".to_string(), "w".to_string()].into();
    let lines = history_lines(&none, &none, &prior, &next, t);
    let got: Vec<_> = lines
        .iter()
        .map(|l| (l.cluster_key.as_str(), l.change))
        .collect();
    assert_eq!(got, vec![("w", Change::Promoted), ("y", Change::Promoted)]);
}

#[test]
fn history_line_holds_keys_and_times_only() {
    let line = HistoryLine::new(at(0), "rust::clippy", Change::Started);
    let json = serde_json::to_string(&line).unwrap();
    assert_eq!(
        json,
        r#"{"schema_version":"lesson-history/1.0","at":"2027-01-01T00:00:00Z","cluster_key":"rust::clippy","change":"started"}"#
    );
}

#[test]
fn fixture_prints_the_expected_numbers() {
    let report = compute(&fixture(), &Settings::default());

    let keys: Vec<_> = report
        .lesson_clusters
        .iter()
        .map(|r| r.cluster_key.as_str())
        .collect();
    assert_eq!(keys, vec!["rust::clippy", "sql::migrations"]);

    // rust::clippy: first exposure is day 0 to day 14 (the second start, on
    // day 35, does not move T0). After = 4 events spread over 28 days, of
    // which the first 2 fall before day 14.
    let clippy = &report.lesson_clusters[0];
    assert_eq!(clippy.t0, at(0));
    assert_eq!(clippy.before_count, 12);
    assert_eq!(clippy.after_count, 2);
    assert_eq!(clippy.after_days, 14.0);
    assert_eq!(clippy.before_per_week, 3.0);
    assert_eq!(clippy.after_per_week, 1.0);
    assert_eq!(clippy.change_pct, Some(-66.67));
    assert!(clippy.in_headline, "14 days is enough");

    // sql::migrations: exposure 21 days; the 3 events after day 35 do not count.
    let sql = &report.lesson_clusters[1];
    assert_eq!(sql.t0, at(14));
    assert_eq!(sql.before_count, 10);
    assert_eq!(sql.after_count, 6);
    assert_eq!(sql.after_days, 21.0);
    assert_eq!(sql.before_per_week, 2.5);
    assert_eq!(sql.after_per_week, 2.0);
    assert_eq!(sql.change_pct, Some(-20.0));

    // Pooled: (2 + 6) / 35 days vs (12 + 10) / 56 days.
    assert_eq!(report.pooled_lesson.before_count, 22);
    assert_eq!(report.pooled_lesson.after_count, 8);
    assert_eq!(report.pooled_lesson.before_per_week, 2.75);
    assert_eq!(report.pooled_lesson.after_per_week, 1.6);
    assert_eq!(report.pooled_lesson.change_pct, Some(-41.82));

    // Comparison: go::fmt 8 -> 6, ts::types 4 -> 4, pooled 12 -> 10.
    let comp: Vec<_> = report
        .comparison_clusters
        .iter()
        .map(|r| (r.cluster_key.as_str(), r.before_count, r.after_count))
        .collect();
    assert_eq!(comp, vec![("go::fmt", 8, 6), ("ts::types", 4, 4)]);
    assert_eq!(report.pooled_comparison.change_pct, Some(-16.67));

    assert_eq!(report.headline.lesson_change_pct, Some(-41.82));
    assert_eq!(report.headline.comparison_change_pct, Some(-16.67));
    assert_eq!(report.headline.difference_points, Some(-25.15));

    // py::imports is promoted now with no record of when.
    assert_eq!(
        report.excluded,
        vec![Exclusion {
            cluster_key: "py::imports".to_string(),
            reason: ExclusionReason::HistoryUnknown,
        }]
    );
    assert_eq!(report.settings, Settings::default());
    assert!(report.history_file && !report.history_git);
}

#[test]
fn a_short_after_window_is_listed_but_left_out_of_the_headline() {
    let mut inputs = fixture();
    inputs.now = at(20);
    let report = compute(&inputs, &Settings::default());
    let sql = &report.lesson_clusters[1];
    assert_eq!(sql.after_days, 6.0);
    assert!(!sql.in_headline);
    assert_eq!(report.pooled_lesson.clusters, 1, "only rust::clippy counts");
}

#[test]
fn settings_filter_the_events() {
    let mut inputs = fixture();
    inputs
        .events
        .push(event(900, "rust::clippy", -1, 1.0, "cursor"));
    let base = compute(&inputs, &Settings::default());
    assert_eq!(base.lesson_clusters[0].before_count, 13);

    let pain = compute(
        &inputs,
        &Settings {
            min_pain: 2.0,
            ..Settings::default()
        },
    );
    assert_eq!(pain.lesson_clusters[0].before_count, 12);

    let harness = compute(
        &inputs,
        &Settings {
            harnesses: vec!["cursor".to_string()],
            ..Settings::default()
        },
    );
    assert_eq!(harness.lesson_clusters[0].before_count, 1);

    let since = compute(
        &inputs,
        &Settings {
            since: Some(at(7)),
            ..Settings::default()
        },
    );
    assert_eq!(since.lesson_clusters.len(), 1);
    assert!(since.excluded.contains(&Exclusion {
        cluster_key: "rust::clippy".to_string(),
        reason: ExclusionReason::BeforeSince,
    }));
}

#[test]
fn a_new_store_has_no_rows() {
    let report = compute(
        &Inputs {
            now: at(0),
            ..Inputs::default()
        },
        &Settings::default(),
    );
    assert!(report.lesson_clusters.is_empty() && report.comparison_clusters.is_empty());
    assert_eq!(report.headline, Headline::default());
    assert!(report.excluded.is_empty());
}

#[test]
fn a_lesson_with_no_start_is_history_unknown() {
    let inputs = Inputs {
        current_lessons: ["rust::eh".to_string()].into(),
        marks: vec![mark(3, "go::old", Change::Ended)],
        now: at(10),
        ..Inputs::default()
    };
    let report = compute(&inputs, &Settings::default());
    assert!(report.lesson_clusters.is_empty());
    let reasons: Vec<_> = report
        .excluded
        .iter()
        .map(|e| (e.cluster_key.as_str(), e.reason))
        .collect();
    assert_eq!(
        reasons,
        vec![
            ("go::old", ExclusionReason::HistoryUnknown),
            ("rust::eh", ExclusionReason::HistoryUnknown),
        ]
    );
}

#[test]
fn a_promoted_cluster_inside_a_lesson_cluster_is_not_a_comparison() {
    let inputs = Inputs {
        marks: vec![
            mark(0, "rust", Change::Started),
            mark(0, "rust::eh", Change::Promoted),
        ],
        now: at(30),
        ..Inputs::default()
    };
    let report = compute(&inputs, &Settings::default());
    assert!(report.comparison_clusters.is_empty());
    assert_eq!(
        report.excluded[0].reason,
        ExclusionReason::OverlapsLessonCluster
    );
}

#[test]
fn merge_takes_git_only_before_the_file() {
    let file = vec![HistoryLine::new(at(10), "b", Change::Started)];
    let git = vec![
        Mark {
            source: HistorySource::Git,
            ..mark(2, "a", Change::Started)
        },
        Mark {
            source: HistorySource::Git,
            ..mark(12, "z", Change::Started)
        },
    ];
    let merged = merge_marks(&file, &git);
    let got: Vec<_> = merged
        .iter()
        .map(|m| (m.cluster_key.as_str(), m.source))
        .collect();
    assert_eq!(
        got,
        vec![("a", HistorySource::Git), ("b", HistorySource::LessonsFile)]
    );
    assert_eq!(merge_marks(&[], &git).len(), 2, "no file: git alone");
}

#[test]
fn hmac_matches_rfc_4231() {
    // Test case 2.
    assert_eq!(
        hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    // Test case 6: a key longer than the block.
    assert_eq!(
        hex(&hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
}

#[test]
fn share_holds_no_content_no_id_and_no_plain_key() {
    let inputs = fixture();
    let settings = Settings {
        harnesses: vec!["claude-code".to_string()],
        ..Settings::default()
    };
    let report = compute(&inputs, &settings);
    let salt = [7u8; 32];
    let share = serde_json::to_string(&to_share(&report, &salt)).unwrap();

    for e in &inputs.events {
        assert!(!share.contains(&e.content), "content leaked: {}", e.content);
        assert!(!share.contains(e.id.as_str()), "id leaked: {}", e.id);
        assert!(
            !share.contains(&e.skill_action),
            "key leaked: {}",
            e.skill_action
        );
        assert!(!share.contains(&e.source_harness), "harness leaked");
    }
    for m in &inputs.marks {
        assert!(
            !share.contains(&m.cluster_key),
            "key leaked: {}",
            m.cluster_key
        );
    }
    assert!(!share.contains("api-server"), "project name leaked");
    assert!(!share.contains(&hex(&salt)), "salt leaked");

    // Stable across runs under one salt, different under another.
    let again = serde_json::to_string(&to_share(&report, &salt)).unwrap();
    assert_eq!(share, again);
    assert_ne!(
        share_key(&salt, "rust::clippy"),
        share_key(&[8u8; 32], "rust::clippy")
    );
    // Counts are untouched.
    let parsed: Report = serde_json::from_str(&share).unwrap();
    assert_eq!(parsed.headline, report.headline);
}

#[test]
fn salt_is_made_once_and_kept() {
    let dir = unique_tmpdir("report-salt");
    let _g = DirGuard(dir.clone());
    let root = AgentRoot::new(&dir);
    fs::create_dir_all(root.dreamd_dir()).unwrap();
    let first = load_or_create_salt(&root, |b| {
        b.fill(1);
        Ok(())
    })
    .unwrap();
    let second = load_or_create_salt(&root, |_| panic!("not called again")).unwrap();
    assert_eq!(first, vec![1u8; 32]);
    assert_eq!(first, second);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(salt_path(&root)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn load_events_reads_the_decay_archive_once_per_id() {
    let dir = unique_tmpdir("report-events");
    let _g = DirGuard(dir.clone());
    let root = AgentRoot::new(&dir);
    fs::create_dir_all(root.episodic_dir()).unwrap();
    fs::create_dir_all(root.snapshots_dir()).unwrap();
    let line = |e: &AgentLearning| format!("{}\n", serde_json::to_string(e).unwrap());
    let live = event(1, "a", 0, 5.0, "x");
    let old = event(2, "a", -100, 5.0, "x");
    fs::write(root.episodic_jsonl(), line(&live) + "not json\n").unwrap();
    fs::write(root.snapshot_file("2026-10-01"), line(&old) + &line(&live)).unwrap();
    let ids: Vec<_> = load_events(&root)
        .unwrap()
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(ids, vec![eid(1), eid(2)]);
}

#[test]
fn git_history_rebuilds_lesson_starts() {
    use git2::{Repository, Signature, Time};

    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let root = AgentRoot::new(dir.path());
    fs::create_dir_all(root.semantic_dir()).unwrap();

    let commit = |day: i64, message: &str, cluster: Option<&str>| {
        match cluster {
            Some(key) => lessons::write_lessons_file(
                &root.lessons_md(),
                &lessons::LessonsFile {
                    last_updated: at(day),
                    prompt_version: "deterministic-only".to_string(),
                    cluster_key: key.to_string(),
                    citations: vec![],
                    lessons: vec![lessons::Lesson {
                        id: eid(1).to_string(),
                        content: "body".to_string(),
                        pinned: false,
                    }],
                },
            )
            .unwrap(),
            None => {
                let _ = fs::remove_file(root.lessons_md());
            }
        }
        let mut index = repo.index().unwrap();
        index
            .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        index.update_all(["*"].iter(), None).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = Signature::new("t", "t@example.com", &Time::new(BASE + day * DAY, 0)).unwrap();
        let parents: Vec<git2::Commit> = repo
            .head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .into_iter()
            .collect();
        let parents: Vec<&git2::Commit> = parents.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parents)
            .unwrap();
    };
    commit(0, "dreamd: cycle 2027-01-01", Some("rust::clippy"));
    commit(3, "a user commit", Some("go::fmt"));
    commit(7, "dreamd: cycle 2027-01-08", Some("rust::clippy"));
    commit(14, "dreamd: cycle 2027-01-15", Some("sql::migrations"));
    commit(21, "dreamd: cycle 2027-01-22", None);

    let mut n = 0;
    let events = spread(&mut n, "go::fmt", -10, 0, 3);
    let marks = git_marks(&root, &events).unwrap();
    let got: Vec<_> = marks
        .iter()
        .map(|m| (m.at, m.cluster_key.as_str(), m.change))
        .collect();
    assert_eq!(
        got,
        vec![
            (at(0), "rust::clippy", Change::Started),
            (at(0), "go::fmt", Change::Promoted),
            (at(14), "rust::clippy", Change::Ended),
            (at(14), "sql::migrations", Change::Started),
            (at(21), "sql::migrations", Change::Ended),
        ]
    );
    assert!(marks.iter().all(|m| m.source == HistorySource::Git));
}

#[test]
fn no_repository_means_no_git_marks() {
    let dir = unique_tmpdir("report-nogit");
    let _g = DirGuard(dir.clone());
    let root = AgentRoot::new(&dir);
    assert!(git_marks(&root, &[]).unwrap().is_empty());
}

/// DMD-146: a 28-day pilot from day 0 with `a::x` on and `b::y` held, both
/// assigned on day 0. `b::y` is also promoted, so outside a pilot it would be
/// a comparison row.
fn holdout_fixture(now_day: i64) -> Inputs {
    let mut n = 0;
    let mut events = Vec::new();
    events.extend(spread(&mut n, "a::x", 0, 28, 4)); // days 0, 7, 14, 21
    events.extend(spread(&mut n, "b::y", 0, 28, 8)); // days 0, 3, 7, 10, 14, 17, 21, 24
    let assign = |key: &str, arm: Arm| Assignment {
        schema_version: holdout::ASSIGNMENT_SCHEMA_VERSION.to_string(),
        at: at(0),
        cluster_key: key.to_string(),
        stratum: "freq=1-3".to_string(),
        arm,
    };
    Inputs {
        events,
        marks: vec![mark(0, "b::y", Change::Promoted)],
        current_lessons: ["a::x".to_string()].into(),
        current_promoted: ["b::y".to_string()].into(),
        now: at(now_day),
        project: None,
        holdout: Some(HoldoutInputs {
            pilot: Pilot {
                schema_version: holdout::PILOT_SCHEMA_VERSION.to_string(),
                started_at: at(0),
                days: 28,
                seed: "07".repeat(32),
                seed_sha256: holdout::seed_commitment(&[7u8; 32]),
                prior_lesson_clusters: vec![],
            },
            assignments: vec![assign("a::x", Arm::On), assign("b::y", Arm::Held)],
            served_bytes: [("a::x".to_string(), 400)].into(),
        }),
    }
}

#[test]
fn a_running_pilot_counts_each_arm_and_lists_no_held_cluster() {
    let report = compute(&holdout_fixture(14), &Settings::default());
    assert_eq!(report.schema_version, REPORT_SCHEMA_VERSION_HOLDOUT);
    let h = report.holdout.as_ref().expect("holdout section");
    assert!(h.running);

    // Up to day 14, after day 0: a::x on day 7; b::y on days 3, 7 and 10.
    assert_eq!((h.on.clusters, h.on.repeats), (1, 1));
    assert_eq!((h.held.clusters, h.held.repeats), (1, 3));
    assert_eq!(h.on.cluster_days, 14.0);
    assert_eq!(h.on.repeats_per_cluster_week, 0.5);
    assert_eq!(h.held.repeats_per_cluster_week, 1.5);
    assert_eq!(h.rate_ratio, Some(0.33));
    assert_eq!(h.on.served_lesson_tokens, 100);
    assert_eq!(h.held.served_lesson_tokens, 0);
    assert_eq!(h.on.at_risk_sessions, None);

    // The held cluster is in no list while the pilot runs.
    assert!(h.clusters.is_empty());
    assert_eq!(h.held_unlisted, 1);
    let listed = report
        .comparison_clusters
        .iter()
        .map(|r| r.cluster_key.as_str())
        .chain(report.excluded.iter().map(|e| e.cluster_key.as_str()));
    assert!(listed.into_iter().all(|k| k != "b::y"));
}

#[test]
fn an_ended_pilot_lists_each_cluster_and_stops_counting_at_its_end() {
    let report = compute(&holdout_fixture(40), &Settings::default());
    let h = report.holdout.as_ref().expect("holdout section");
    assert!(!h.running);
    assert_eq!(h.held_unlisted, 0);

    // Day 0 is the assignment itself; day 28 ends the pilot.
    assert_eq!((h.on.repeats, h.held.repeats), (3, 7));
    assert_eq!((h.on.cluster_days, h.held.cluster_days), (28.0, 28.0));
    assert_eq!(h.rate_ratio, Some(0.43));
    assert_eq!(h.pilot_events, 12);
    assert_eq!(h.pilot_new_clusters, 2);
    assert_eq!(h.strata, vec!["freq=1-3".to_string()]);
    let keys: Vec<(&str, Arm)> = h
        .clusters
        .iter()
        .map(|c| (c.cluster_key.as_str(), c.arm))
        .collect();
    assert_eq!(keys, vec![("a::x", Arm::On), ("b::y", Arm::Held)]);
    assert!(report
        .comparison_clusters
        .iter()
        .any(|r| r.cluster_key == "b::y"));

    // A salt from the OS, as the real one is: the test holds for any salt.
    let mut salt = [0u8; 32];
    getrandom::getrandom(&mut salt).expect("salt from the OS");
    let share = to_share(&report, &salt);
    let shared = share.holdout.unwrap();
    assert!(shared
        .clusters
        .iter()
        .all(|c| c.cluster_key != "a::x" && c.cluster_key != "b::y"));
    assert_eq!(shared.seed_sha256, h.seed_sha256);
}

#[test]
fn a_report_without_a_pilot_keeps_the_old_schema() {
    let report = compute(&fixture(), &Settings::default());
    assert!(report.holdout.is_none());
    assert_ne!(report.schema_version, REPORT_SCHEMA_VERSION_HOLDOUT);
    assert!(!serde_json::to_string(&report).unwrap().contains("holdout"));
}

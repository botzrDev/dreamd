use super::*;
use crate::lessons::{Lesson, LessonsFile};

const SEED: [u8; 32] = [7u8; 32];
const NOW: i64 = 1_747_137_600;

fn ts(sec: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(sec, 0).unwrap()
}

fn section(key: &str, tag: &str) -> LessonsFile {
    LessonsFile {
        last_updated: ts(NOW),
        prompt_version: "dream-cycle/v1.1@2026-05-13".to_string(),
        cluster_key: key.to_string(),
        citations: vec![],
        lessons: vec![Lesson {
            id: "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string(),
            content: format!("{key} {tag}"),
            pinned: false,
        }],
    }
}

fn doc(keys: &[&str]) -> LessonsDoc {
    LessonsDoc {
        sections: keys.iter().map(|k| section(k, "v1")).collect(),
    }
}

fn pilot(prior: &[&str]) -> Pilot {
    Pilot {
        schema_version: PILOT_SCHEMA_VERSION.to_string(),
        started_at: ts(NOW - 3600),
        days: 28,
        seed: hex(&SEED),
        seed_sha256: seed_commitment(&SEED),
        prior_lesson_clusters: prior.iter().map(|s| (*s).to_string()).collect(),
    }
}

fn event(seq: usize, cluster: &str, at: i64) -> dreamd_protocol::AgentLearning {
    dreamd_protocol::AgentLearning {
        x_source: None,
        schema_version: "1.0.0".to_string(),
        id: dreamd_protocol::EventId::parse(&format!("evt_01ARZ3NDEKTSV4RRFFQ69G{seq:04}"))
            .unwrap(),
        timestamp: ts(at),
        pain: 5.0,
        importance: 5.0,
        pinned: false,
        skill_action: cluster.to_string(),
        source_harness: "test".to_string(),
        content: format!("e{seq}"),
    }
}

fn raw_of(events: &[dreamd_protocol::AgentLearning]) -> Vec<RawLine> {
    let log: String = events
        .iter()
        .map(|e| format!("{}\n", serde_json::to_string(e).unwrap()))
        .collect();
    crate::episodic::raw_lines(log.as_bytes())
}

/// `n` events in each cluster, one an hour apart before `NOW`.
fn raw_for(clusters: &[(&str, usize)]) -> Vec<RawLine> {
    let mut events = Vec::new();
    for (cluster, n) in clusters {
        for i in 0..*n {
            let seq = events.len();
            events.push(event(seq, cluster, NOW - 3600 * (i as i64 + 1)));
        }
    }
    raw_of(&events)
}

#[test]
fn strata_are_the_frequency_tiers() {
    assert_eq!(stratum_for(0), "freq=1-3");
    assert_eq!(stratum_for(3), "freq=1-3");
    assert_eq!(stratum_for(4), "freq=4-9");
    assert_eq!(stratum_for(9), "freq=4-9");
    assert_eq!(stratum_for(10), "freq=10+");
}

#[test]
fn each_block_of_two_has_one_cluster_in_each_arm() {
    for seed_byte in 0u8..8 {
        let seed = [seed_byte; 32];
        for stratum in ["freq=1-3", "freq=4-9", "freq=10+"] {
            for block in 0..20 {
                let a = arm_for(&seed, stratum, 2 * block);
                let b = arm_for(&seed, stratum, 2 * block + 1);
                assert_ne!(a, b, "block {block} of {stratum} is 1:1");
                assert_eq!(a, arm_for(&seed, stratum, 2 * block), "deterministic");
            }
        }
    }
}

#[test]
fn the_first_arm_of_a_block_varies_with_the_seed() {
    let firsts: BTreeSet<Arm> = (0u8..32)
        .map(|b| arm_for(&[b; 32], "freq=1-3", 0))
        .collect();
    assert_eq!(firsts.len(), 2, "both arms come first for some seed");
}

#[test]
fn a_seed_parses_from_64_hex_digits_only() {
    let s = hex(&SEED);
    assert_eq!(parse_seed_arg(&s).unwrap(), SEED);
    assert!(parse_seed_arg("abc").is_err());
    assert!(parse_seed_arg(&"zz".repeat(32)).is_err());
    assert_eq!(seed_commitment(&SEED).len(), 64);
    assert_ne!(seed_commitment(&SEED), s, "the commitment is not the seed");
}

#[test]
fn a_pilot_runs_from_its_start_for_its_days() {
    let p = pilot(&[]);
    assert!(!p.is_active(ts(NOW - 7200)));
    assert!(p.is_active(ts(NOW)));
    assert!(!p.is_active(p.ends_at()));
    assert_eq!(p.seed_bytes(), Some(SEED));
}

#[test]
fn route_serves_prior_clusters_and_assigns_new_ones_by_stratum() {
    let p = pilot(&["old::one"]);
    let raw = raw_for(&[("a::x", 1), ("b::y", 2), ("c::z", 5)]);
    let d = doc(&["old::one", "a::x", "b::y", "c::z"]);

    let r = route(&p, &SEED, &[], &d, &raw, ts(NOW));

    let new: Vec<(&str, &str)> = r
        .new
        .iter()
        .map(|a| (a.cluster_key.as_str(), a.stratum.as_str()))
        .collect();
    assert_eq!(
        new,
        vec![
            ("a::x", "freq=1-3"),
            ("b::y", "freq=1-3"),
            ("c::z", "freq=4-9")
        ],
        "the prior cluster is never assigned"
    );
    assert_eq!(r.new[0].arm, arm_for(&SEED, "freq=1-3", 0));
    assert_eq!(r.new[1].arm, arm_for(&SEED, "freq=1-3", 1));
    assert_eq!(r.new[2].arm, arm_for(&SEED, "freq=4-9", 0));
    assert_ne!(r.new[0].arm, r.new[1].arm, "one block of two in freq=1-3");

    assert_eq!(r.served.sections[0].cluster_key, "old::one");
    let held: Vec<&str> = r.held.cluster_keys().collect();
    let expect_held: Vec<&str> = r
        .new
        .iter()
        .filter(|a| a.arm == Arm::Held)
        .map(|a| a.cluster_key.as_str())
        .collect();
    assert_eq!(held, expect_held);
    assert_eq!(r.served.sections.len() + r.held.sections.len(), 4);
}

#[test]
fn route_keeps_an_assigned_arm_and_counts_it_toward_its_block() {
    let p = pilot(&[]);
    let first = arm_for(&SEED, "freq=1-3", 0);
    let earlier = vec![Assignment {
        schema_version: ASSIGNMENT_SCHEMA_VERSION.to_string(),
        at: ts(NOW - 60),
        cluster_key: "a::x".to_string(),
        stratum: "freq=1-3".to_string(),
        arm: first,
    }];
    let d = doc(&["a::x", "b::y"]);

    let r = route(&p, &SEED, &earlier, &d, &raw_for(&[]), ts(NOW));

    assert_eq!(r.new.len(), 1, "only the new cluster is assigned");
    assert_eq!(r.new[0].cluster_key, "b::y");
    assert_eq!(r.new[0].arm, arm_for(&SEED, "freq=1-3", 1));
    assert_ne!(r.new[0].arm, first, "it completes the first block");
    let a_held = r.held.cluster_keys().any(|k| k == "a::x");
    assert_eq!(a_held, first == Arm::Held, "a::x keeps its arm");
}

#[test]
fn events_older_than_the_tier_window_do_not_count() {
    let old = NOW - DAY_SEC * (TIER_WINDOW_DAYS + 1);
    let events: Vec<_> = (0..12).map(|i| event(i, "a::x", old)).collect();
    let r = route(
        &pilot(&[]),
        &SEED,
        &[],
        &doc(&["a::x"]),
        &raw_of(&events),
        ts(NOW),
    );
    assert_eq!(r.new[0].stratum, "freq=1-3");
}

#[test]
fn merge_held_replaces_a_cluster_in_place_and_keeps_the_rest() {
    let prior = LessonsDoc {
        sections: vec![section("a::x", "v1"), section("b::y", "v1")],
    };
    let held = LessonsDoc {
        sections: vec![section("b::y", "v2"), section("c::z", "v1")],
    };
    let merged = merge_held(&prior, &held);
    assert_eq!(
        merged.cluster_keys().collect::<Vec<_>>(),
        vec!["a::x", "b::y", "c::z"]
    );
    assert_eq!(merged.sections[1].lessons[0].content, "b::y v2");
}

#[test]
fn start_refuses_a_second_pilot_and_bad_days() {
    let dir = tempfile::tempdir().unwrap();
    let root = AgentRoot::new(dir.path());
    fs::create_dir_all(root.dreamd_dir()).unwrap();

    assert!(matches!(
        start(&root, ts(NOW), 0, SEED),
        Err(HoldoutError::BadDays)
    ));
    assert!(matches!(
        start(&root, ts(NOW), MAX_PILOT_DAYS + 1, SEED),
        Err(HoldoutError::BadDays)
    ));
    let p = start(&root, ts(NOW), 14, SEED).expect("first start");
    assert_eq!(p.days, 14);
    assert_eq!(read_pilot(&root).unwrap(), Some(p));
    assert!(matches!(
        start(&root, ts(NOW + 60), 14, SEED),
        Err(HoldoutError::AlreadyStarted(..))
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(pilot_path(&root))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "the seed file is private");
    }
}

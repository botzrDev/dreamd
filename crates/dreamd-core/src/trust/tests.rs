//! DMD-251: the trust label join at recall.

use std::fs;

use chrono::{DateTime, Utc};
use dreamd_protocol::{AgentLearning, EventId};

use super::*;
use crate::labels::{AppendEvidence, Channel, ProjectTokenEvidence};
use crate::lessons::{Lesson, LessonsDoc, LessonsFile};
use crate::provenance::{Kind, Ledger, LessonInput, REMOVAL_SCHEMA_VERSION_1_0};

const NOW: i64 = 1_765_000_000;

fn eid(c: char) -> String {
    format!("evt_01ARZ3NDEKTSV4RRFFQ69G5FA{c}")
}

fn lsn(c: char) -> String {
    format!("lsn_{}", eid(c))
}

struct Store {
    _dir: tempfile::TempDir,
    root: AgentRoot,
}

impl Store {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(dir.path().to_path_buf());
        fs::create_dir_all(root.episodic_jsonl().parent().unwrap()).unwrap();
        fs::create_dir_all(root.provenance_dir()).unwrap();
        fs::create_dir_all(root.lessons_md().parent().unwrap()).unwrap();
        Self { _dir: dir, root }
    }

    /// Write the log with exactly `live`.
    fn live(&self, live: &[char]) {
        let mut out = String::new();
        for c in live {
            let event = AgentLearning {
                x_source: None,
                schema_version: "1.0.0".into(),
                id: EventId::parse(&eid(*c)).unwrap(),
                timestamp: DateTime::<Utc>::from_timestamp(NOW, 0).unwrap(),
                pain: 5.0,
                importance: 5.0,
                pinned: false,
                skill_action: "rust::eh".into(),
                source_harness: "test".into(),
                content: format!("event {c}"),
            };
            out.push_str(&serde_json::to_string(&event).unwrap());
            out.push('\n');
        }
        fs::write(self.root.episodic_jsonl(), out).unwrap();
    }

    /// Append one label line for `c` on `channel`, capped at `cap`.
    fn label(&self, c: char, channel: Channel, cap: Option<&str>) {
        let evidence =
            AppendEvidence::on(channel, ProjectTokenEvidence::NotChecked).with_caller(cap, None);
        let line = evidence.line(&eid(c), labels::rfc3339(NOW), "test");
        let mut bytes = fs::read(self.root.provenance_labels()).unwrap_or_default();
        bytes.extend(serde_json::to_vec(&line).unwrap());
        bytes.push(b'\n');
        fs::write(self.root.provenance_labels(), bytes).unwrap();
    }

    /// A label line for `c` signed as `client` with `counter`, checked `check`.
    fn client_label(
        &self,
        c: char,
        client: &str,
        name: &str,
        counter: u64,
        check: crate::clients::ClientCheck,
    ) {
        let mut evidence = AppendEvidence::on(Channel::UnixSocket, ProjectTokenEvidence::Ok);
        evidence.client = Some(Box::new(crate::clients::ClientEvidence {
            client_id: client.into(),
            name: Some(name.into()),
            counter,
            check,
        }));
        let line = evidence.line(&eid(c), labels::rfc3339(NOW), "test");
        let mut bytes = fs::read(self.root.provenance_labels()).unwrap_or_default();
        bytes.extend(serde_json::to_vec(&line).unwrap());
        bytes.push(b'\n');
        fs::write(self.root.provenance_labels(), bytes).unwrap();
    }

    fn ledger(&self) -> Ledger {
        Ledger::open(self.root.provenance_ledger())
    }

    fn inputs(&self, cycle: &str, to: &str, from: &[&str]) {
        let inputs: Vec<LessonInput> = from
            .iter()
            .map(|f| LessonInput {
                from: (*f).to_owned(),
                to: to.to_owned(),
                cycle_id: cycle.to_owned(),
            })
            .collect();
        self.ledger().append_inputs(&inputs).unwrap();
    }

    fn lessons(&self, sections: &[(char, &[char])]) {
        let doc = LessonsDoc {
            sections: sections
                .iter()
                .enumerate()
                .map(|(i, (exemplar, cites))| LessonsFile {
                    last_updated: DateTime::<Utc>::from_timestamp(NOW, 0).unwrap(),
                    prompt_version: "deterministic".into(),
                    cluster_key: format!("rust::k{i}"),
                    citations: cites.iter().map(|c| eid(*c)).collect(),
                    lessons: vec![Lesson {
                        id: eid(*exemplar),
                        content: format!("lesson {exemplar}"),
                        pinned: false,
                    }],
                })
                .collect(),
        };
        lessons::write_lessons_doc(&self.root.lessons_md(), &doc).unwrap();
    }

    fn removal(&self, c: char, cap: Option<Label>) {
        let record = RemovalLine {
            schema_version: if cap.is_some() {
                provenance::REMOVAL_SCHEMA_VERSION.into()
            } else {
                REMOVAL_SCHEMA_VERSION_1_0.into()
            },
            at: labels::rfc3339(NOW),
            event_id: eid(c),
            ledger_root: "00".repeat(32),
            receipt_sha256: "11".repeat(32),
            label: cap.map(|l| l.as_str().to_owned()),
            rank: cap.map(Label::rank),
            signature: None,
        };
        let mut bytes = fs::read(self.root.provenance_removals()).unwrap_or_default();
        bytes.extend(serde_json::to_vec(&record).unwrap());
        bytes.push(b'\n');
        fs::write(self.root.provenance_removals(), bytes).unwrap();
    }

    fn trust(&self, id: &str) -> Trust {
        TrustIndex::load(&self.root, NOW).unwrap().trust_of(id)
    }
}

#[test]
fn an_event_reads_its_own_label() {
    let s = Store::new();
    s.live(&['A', 'B', 'C']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::Migration, None);
    let a = s.trust(&eid('A'));
    assert_eq!((a.label, a.rank, a.sources), ("local_unverified", 20, 1));
    assert_eq!(a.lowest_source.as_deref(), Some(eid('A').as_str()));
    assert!(!a.stale);
    assert_eq!(a.computed_at, labels::rfc3339(NOW));
    assert_eq!(s.trust(&eid('B')).label, "legacy");
    // No label line: unknown.
    assert_eq!(s.trust(&eid('C')).label, "unknown");
    // Not live: unknown, no sources.
    let gone = s.trust(&eid('D'));
    assert_eq!((gone.label, gone.sources), ("unknown", 0));
    assert_eq!(gone.lowest_source, None);
    // An id the index stored empty.
    assert_eq!(s.trust("").label, "unknown");
}

#[test]
fn a_lesson_reads_the_lowest_label_of_its_latest_cycle_inputs() {
    let s = Store::new();
    s.live(&['A', 'B', 'C']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::Migration, None);
    s.label('C', Channel::UnixSocket, None);
    s.lessons(&[('A', &['A'])]);
    s.inputs("cyc_1", &lsn('A'), &[&eid('A'), &eid('B'), &eid('C')]);

    let t = s.trust(&lsn('A'));
    assert_eq!((t.label, t.rank, t.sources), ("legacy", 10, 3));
    assert_eq!(t.lowest_source.as_deref(), Some(eid('B').as_str()));
    assert!(!t.stale);

    // A later cycle that no longer used `B`: only its inputs count, so the
    // label can go up.
    s.inputs("cyc_2", &lsn('A'), &[&eid('A'), &eid('C')]);
    let t = s.trust(&lsn('A'));
    assert_eq!((t.label, t.sources), ("local_unverified", 2));
}

#[test]
fn citations_count_and_recurrence_does_not() {
    let s = Store::new();
    s.live(&['A', 'B']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::Migration, None);
    // A lesson written before lesson inputs: its section's citations count.
    s.lessons(&[('A', &['A', 'B'])]);
    s.ledger()
        .append(&[
            (Kind::LessonCitation, eid('A'), lsn('A')),
            (Kind::LessonCitation, eid('B'), lsn('A')),
            (Kind::Recurrence, eid('A'), "rust::k0".into()),
        ])
        .unwrap();
    let t = s.trust(&lsn('A'));
    assert_eq!((t.label, t.sources), ("legacy", 2));
}

#[test]
fn no_live_source_is_unknown() {
    let s = Store::new();
    s.live(&[]);
    s.lessons(&[('A', &['A'])]);
    let t = s.trust(&lsn('A'));
    assert_eq!((t.label, t.sources, t.stale), ("unknown", 0, false));
    // A lesson with no section and no edges at all.
    assert_eq!(s.trust(&lsn('Z')).label, "unknown");
}

#[test]
fn a_trust_cap_on_a_source_caps_the_lesson() {
    let s = Store::new();
    s.live(&['A', 'B']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::UnixSocket, Some("unknown"));
    s.lessons(&[('A', &['A'])]);
    s.inputs("cyc_1", &lsn('A'), &[&eid('A'), &eid('B')]);
    assert_eq!(s.trust(&lsn('A')).label, "unknown");
}

#[test]
fn a_forgotten_source_caps_the_label_and_marks_it_stale_until_the_next_cycle() {
    let s = Store::new();
    s.live(&['A', 'C']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::UnixSocket, None);
    s.label('C', Channel::UnixSocket, None);
    s.lessons(&[('A', &['A'])]);
    s.inputs("cyc_1", &lsn('A'), &[&eid('A'), &eid('B'), &eid('C')]);
    // `B` was forgotten; its removal record kept `legacy` as the cap.
    s.removal('B', Some(Label::Legacy));

    let t = s.trust(&lsn('A'));
    assert_eq!((t.label, t.sources, t.stale), ("legacy", 2, true));
    assert_eq!(t.lowest_source.as_deref(), Some(eid('B').as_str()));

    // The next cycle writes the lesson without `B`: no longer stale.
    s.inputs("cyc_2", &lsn('A'), &[&eid('A'), &eid('C')]);
    let t = s.trust(&lsn('A'));
    assert_eq!(
        (t.label, t.sources, t.stale),
        ("local_unverified", 2, false)
    );
}

#[test]
fn a_removal_record_without_a_cap_falls_back_to_the_label_line() {
    let s = Store::new();
    s.live(&['A']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::Migration, None);
    s.lessons(&[('A', &['A'])]);
    // Written before lesson inputs: the ledger's citations are what the
    // body was written from.
    s.ledger()
        .append(&[
            (Kind::LessonCitation, eid('A'), lsn('A')),
            (Kind::LessonCitation, eid('B'), lsn('A')),
        ])
        .unwrap();
    s.removal('B', None);
    let t = s.trust(&lsn('A'));
    assert_eq!((t.label, t.stale), ("legacy", true));
}

#[test]
fn a_decayed_input_is_left_out_without_a_cap() {
    let s = Store::new();
    s.live(&['A']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::Migration, None);
    s.lessons(&[('A', &['A'])]);
    s.inputs("cyc_1", &lsn('A'), &[&eid('A'), &eid('B')]);
    let t = s.trust(&lsn('A'));
    assert_eq!(
        (t.label, t.sources, t.stale),
        ("local_unverified", 1, false)
    );
}

#[test]
fn a_lesson_built_from_a_lesson_joins_through_it() {
    let s = Store::new();
    s.live(&['A', 'B', 'C']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::Migration, None);
    s.label('C', Channel::UnixSocket, None);
    s.inputs("cyc_1", &lsn('B'), &[&eid('B')]);
    s.inputs("cyc_2", &lsn('C'), &[&eid('C'), &lsn('B')]);
    let t = s.trust(&lsn('C'));
    assert_eq!((t.label, t.sources), ("legacy", 2));
    assert_eq!(t.lowest_source.as_deref(), Some(eid('B').as_str()));
}

#[test]
fn an_edge_that_would_make_a_cycle_is_refused_and_the_rest_are_written() {
    let s = Store::new();
    s.live(&['A', 'B']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::UnixSocket, None);
    s.inputs("cyc_1", &lsn('B'), &[&eid('B'), &lsn('A')]);
    // `A` from `B` would close A -> B -> A; a self edge is a cycle too.
    s.inputs("cyc_2", &lsn('A'), &[&eid('A'), &lsn('B'), &lsn('A')]);
    let ledger = fs::read_to_string(s.root.provenance_ledger()).unwrap();
    assert!(ledger.contains(&format!(
        "\"from\":\"{}\",\"to\":\"{}\",\"cycle_id\":\"cyc_2\"",
        eid('A'),
        lsn('A')
    )));
    assert!(!ledger.contains(&format!(
        "\"from\":\"{}\",\"to\":\"{}\"",
        lsn('B'),
        lsn('A')
    )));
    assert!(!ledger.contains(&format!(
        "\"from\":\"{}\",\"to\":\"{}\"",
        lsn('A'),
        lsn('A')
    )));
    // A fresh appender reads the lesson edges back and still refuses.
    s.inputs("cyc_3", &lsn('A'), &[&lsn('B')]);
    assert!(!fs::read_to_string(s.root.provenance_ledger())
        .unwrap()
        .contains(&format!(
            "\"from\":\"{}\",\"to\":\"{}\"",
            lsn('B'),
            lsn('A')
        )));
}

#[test]
fn a_cycle_written_by_hand_reads_unknown() {
    let s = Store::new();
    s.live(&['A', 'B']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::UnixSocket, None);
    let line = |from: &str, to: &str| {
        format!(
            "{{\"schema_version\":\"provenance/1.0\",\"kind\":\"lesson_input\",\"from\":\"{from}\",\"to\":\"{to}\",\"cycle_id\":\"cyc_x\"}}\n"
        )
    };
    let ledger = [
        line(&eid('A'), &lsn('A')),
        line(&lsn('B'), &lsn('A')),
        line(&eid('B'), &lsn('B')),
        line(&lsn('A'), &lsn('B')),
    ]
    .concat();
    fs::write(s.root.provenance_ledger(), ledger).unwrap();
    assert_eq!(s.trust(&lsn('A')).label, "unknown");
    assert_eq!(s.trust(&lsn('B')).label, "unknown");
}

#[test]
fn adding_a_source_never_raises_a_label() {
    let channels = [
        (Channel::Migration, None),
        (Channel::UnixSocket, None),
        (Channel::UnixSocket, Some("unknown")),
        (Channel::Daemon, None),
    ];
    for (i, first) in channels.iter().enumerate() {
        for second in &channels[i..] {
            let s = Store::new();
            s.live(&['A', 'B']);
            s.label('A', first.0, first.1);
            s.label('B', second.0, second.1);
            s.inputs("cyc_1", &lsn('A'), &[&eid('A')]);
            let one = s.trust(&lsn('A'));
            s.inputs("cyc_2", &lsn('A'), &[&eid('A'), &eid('B')]);
            let two = s.trust(&lsn('A'));
            assert!(two.rank <= one.rank, "{first:?} {second:?}");
        }
    }
}

#[test]
fn the_cache_reloads_when_a_file_changes_and_writes_nothing() {
    let s = Store::new();
    s.live(&['A']);
    s.label('A', Channel::Migration, None);
    let before: Vec<_> = fs::read_dir(s.root.provenance_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    let first = cached(&s.root, NOW).unwrap();
    assert!(Arc::ptr_eq(&first, &cached(&s.root, NOW).unwrap()));
    assert_eq!(first.trust_of(&eid('A')).label, "legacy");

    s.label('A', Channel::UnixSocket, Some("unknown"));
    let second = cached(&s.root, NOW).unwrap();
    assert_eq!(second.trust_of(&eid('A')).label, "unknown");

    let after: Vec<_> = fs::read_dir(s.root.provenance_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(before, after, "the join writes no file");
}

#[test]
fn stored_names_read_down_to_their_rank() {
    assert_eq!(Label::from_stored(Some("legacy"), Some(10)), Label::Legacy);
    assert_eq!(
        Label::from_stored(Some("future"), Some(35)),
        Label::RegisteredClient
    );
    assert_eq!(Label::from_stored(Some("future"), None), Label::Unknown);
    assert_eq!(Label::from_stored(None, Some(5)), Label::Unknown);
}

#[test]
fn a_dream_cycle_writes_lesson_inputs_and_the_lesson_reads_its_sources() {
    let s = Store::new();
    s.live(&['A', 'B', 'C']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::Migration, None);
    s.label('C', Channel::UnixSocket, None);
    let ledger = s.ledger();
    crate::consolidation::run_deterministic_dream_cycle(&s.root, &ledger, NOW + 60).unwrap();

    let text = fs::read_to_string(s.root.provenance_ledger()).unwrap();
    let inputs: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("\"kind\":\"lesson_input\""))
        .collect();
    assert_eq!(inputs.len(), 3, "{text}");
    assert!(inputs.iter().all(|l| l.contains("\"cycle_id\":\"cyc_")));

    let doc = lessons::read_lessons_doc(&s.root.lessons_md()).unwrap();
    let lesson = format!("lsn_{}", doc.sections[0].lessons[0].id);
    let t = s.trust(&lesson);
    assert_eq!((t.label, t.sources, t.stale), ("legacy", 3, false));
    assert_eq!(t.lowest_source.as_deref(), Some(eid('B').as_str()));

    // The Merkle root ignores the input lines: a reader that skips the
    // kind computes the same root.
    let report = provenance::verify(&s.root).unwrap();
    assert!(report.corrupt_lines.is_empty());
    assert_eq!(report.skipped_unknown_kind, 0);
    let without: String = text
        .lines()
        .filter(|l| !l.contains("\"kind\":\"lesson_input\""))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_eq!(report.root, provenance::root_of(without.as_bytes()));
    assert!(report.orphans.is_empty());
}

#[test]
fn removal_records_of_both_versions_verify_and_a_mixed_one_is_corrupt() {
    let s = Store::new();
    s.removal('A', None);
    s.removal('B', Some(Label::Legacy));
    let mut bytes = fs::read(s.root.provenance_removals()).unwrap();
    // A 1.1 record without its label keys.
    bytes.extend(
        format!(
            "{{\"schema_version\":\"removal/1.1\",\"at\":\"2025-01-01T00:00:00Z\",\"event_id\":\"{}\",\"ledger_root\":\"{}\",\"receipt_sha256\":\"{}\"}}\n",
            eid('C'),
            "00".repeat(32),
            "11".repeat(32)
        )
        .into_bytes(),
    );
    fs::write(s.root.provenance_removals(), bytes).unwrap();
    let report = provenance::verify_removals(&s.root).unwrap();
    assert_eq!(report.records.len(), 2);
    assert_eq!(report.corrupt_lines, vec![3]);
    assert_eq!(report.records[0].record.cap(), None);
    assert_eq!(report.records[1].record.cap(), Some(Label::Legacy));
}

// ---- doctor --trust (DMD-252) ----

#[test]
fn check_counts_live_events_per_label_and_channel() {
    let s = Store::new();
    s.live(&['A', 'B', 'C', 'D']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::Migration, None);
    s.label('C', Channel::InProcess, Some("unknown"));
    // A second line for A, lower: it sets A's label and channel.
    s.label('A', Channel::Migration, None);
    // A line for an event that left the log is kept and counted, not a fault.
    s.label('Z', Channel::UnixSocket, None);
    let report = check::check(&s.root, NOW).unwrap();
    assert_eq!(report.live_events, 4);
    assert_eq!(report.unlabelled, vec![eid('D')]);
    assert_eq!(report.faults(), 1, "{report:?}");
    assert_eq!(report.lines_for_gone_events, 1);
    let by_label: Vec<(Label, u64)> = report.by_label.into_iter().collect();
    assert_eq!(
        by_label,
        vec![
            (Label::Unknown, 2),
            (Label::Legacy, 2),
            (Label::LocalUnverified, 0),
            (Label::RegisteredClient, 0),
            (Label::Daemon, 0),
        ]
    );
    let by_channel: Vec<(String, u64)> = report.by_channel.into_iter().collect();
    assert_eq!(
        by_channel,
        vec![
            ("in_process".to_owned(), 1),
            ("migration".to_owned(), 2),
            ("none".to_owned(), 1),
        ]
    );
    assert_eq!(report.counter_rollbacks, 0);
    assert_eq!(report.harness_mismatch, 0);
}

// ---- registered clients (DMD-253) ----

#[test]
fn check_finds_counter_rollbacks_and_counts_harness_mismatches() {
    use crate::clients::ClientCheck;
    let s = Store::new();
    s.live(&['A', 'B', 'C', 'D', 'E', 'F']);
    let (one, two) = ("cli_0000000000000001", "cli_0000000000000002");
    // Named "test", the claimed harness: no mismatch.
    s.client_label('A', one, "test", 10, ClientCheck::Ok);
    s.client_label('B', two, "cursor", 5, ClientCheck::Ok);
    // Not accepted: never a rollback, never a mismatch.
    s.client_label('C', one, "test", 3, ClientCheck::Replayed);
    s.client_label('D', one, "test", 12, ClientCheck::Ok);
    // Edited by hand: an accepted counter at or below an earlier one.
    s.client_label('E', one, "test", 12, ClientCheck::Ok);
    s.client_label('F', two, "cursor", 4, ClientCheck::Ok);
    let report = check::check(&s.root, NOW).unwrap();
    assert_eq!(report.counter_rollbacks, 2);
    assert_eq!(
        report.counter_rollback_lines,
        vec![(5, one.to_owned()), (6, two.to_owned())]
    );
    assert_eq!(report.faults(), 2, "{report:?}");
    assert_eq!(report.harness_mismatch, 2, "B and F name cursor, not test");
    assert_eq!(report.by_label[&Label::RegisteredClient], 5);
    assert_eq!(report.by_label[&Label::LocalUnverified], 1);
}

#[test]
fn check_of_a_labelled_store_is_clean_and_writes_nothing() {
    let s = Store::new();
    s.live(&['A']);
    s.label('A', Channel::UnixSocket, None);
    let before = fs::read(s.root.provenance_labels()).unwrap();
    let report = check::check(&s.root, NOW).unwrap();
    assert_eq!(report.faults(), 0, "{report:?}");
    assert_eq!(report.labels.entries.len(), 1);
    assert_eq!(fs::read(s.root.provenance_labels()).unwrap(), before);
    assert!(!s.root.provenance_roots().exists());
}

#[test]
fn check_flags_a_corrupt_label_line() {
    let s = Store::new();
    s.live(&['A']);
    s.label('A', Channel::UnixSocket, None);
    let path = s.root.provenance_labels();
    let mut bytes = fs::read(&path).unwrap();
    let raised = String::from_utf8(bytes.clone())
        .unwrap()
        .replace("\"rank\":20", "\"rank\":40");
    bytes.extend(raised.as_bytes());
    bytes.extend(b"garbage\n");
    fs::write(&path, bytes).unwrap();
    let report = check::check(&s.root, NOW).unwrap();
    assert_eq!(report.labels.corrupt_lines, vec![2, 3]);
    assert_eq!(report.faults(), 2);
}

#[test]
fn check_flags_every_lesson_on_a_cycle_of_inputs() {
    let s = Store::new();
    s.live(&['A', 'B', 'C']);
    for c in ['A', 'B', 'C'] {
        s.label(c, Channel::UnixSocket, None);
    }
    let line = |from: &str, to: &str| {
        format!(
            "{{\"schema_version\":\"provenance/1.0\",\"kind\":\"lesson_input\",\"from\":\"{from}\",\"to\":\"{to}\",\"cycle_id\":\"cyc_x\"}}\n"
        )
    };
    let ledger = [
        line(&eid('A'), &lsn('A')),
        line(&lsn('B'), &lsn('A')),
        line(&lsn('A'), &lsn('B')),
        // C reads B, but is not on the cycle itself.
        line(&lsn('B'), &lsn('C')),
    ]
    .concat();
    fs::write(s.root.provenance_ledger(), ledger).unwrap();
    let report = check::check(&s.root, NOW).unwrap();
    assert_eq!(report.edge_cycles, vec![lsn('A'), lsn('B')]);
    assert_eq!(report.faults(), 2);
}

#[test]
fn check_reports_a_label_line_edited_under_a_stored_root() {
    let s = Store::new();
    s.live(&['A']);
    s.label('A', Channel::UnixSocket, None);
    s.inputs("cyc_1", &lsn('A'), &[&eid('A')]);
    s.ledger().record_root(NOW).unwrap();
    let report = check::check(&s.root, NOW).unwrap();
    assert_eq!(report.faults(), 0, "{report:?}");
    assert_eq!(report.covered_lines, 1);

    let path = s.root.provenance_labels();
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        text.replace(
            "\"claimed_harness\":\"test\"",
            "\"claimed_harness\":\"tesx\"",
        ),
    )
    .unwrap();
    let report = check::check(&s.root, NOW).unwrap();
    let reasons: Vec<_> = report.root_faults.iter().map(|f| f.reason).collect();
    assert_eq!(reasons, vec![provenance::RootMismatch::LabelsChanged]);
}

// ---- shared-memory source facts (DMD-254) ----

const ONE: &str = "cli_0000000000000001";
const TWO: &str = "cli_0000000000000002";

#[test]
fn an_events_observer_is_its_checked_client_else_local_or_unknown() {
    use crate::clients::ClientCheck;
    let s = Store::new();
    s.live(&['A', 'B', 'C', 'D', 'E', 'F', 'G']);
    s.client_label('A', ONE, "test", 1, ClientCheck::Ok);
    // A MAC that did not check never names its client.
    s.client_label('B', TWO, "test", 1, ClientCheck::Invalid);
    s.label('C', Channel::UnixSocket, None);
    s.label('D', Channel::Migration, None);
    // `dreamd mcp --bind` caps its appends at unknown.
    s.label('E', Channel::UnixSocket, Some("unknown"));
    s.label('F', Channel::Daemon, None);
    // G has no label line.
    let observers = |c: char| s.trust(&eid(c)).observers;
    assert_eq!(observers('A'), vec![ONE.to_owned()]);
    assert_eq!(observers('B'), vec!["local".to_owned()]);
    assert_eq!(observers('C'), vec!["local".to_owned()]);
    assert_eq!(observers('D'), vec!["local".to_owned()]);
    assert_eq!(observers('E'), vec!["unknown".to_owned()]);
    assert_eq!(observers('F'), vec!["local".to_owned()]);
    assert_eq!(observers('G'), vec!["unknown".to_owned()]);
    // Not live: no observers.
    assert!(observers('H').is_empty());
    // Never source_harness: every line above claims "test".
    for c in ['A', 'B', 'C', 'D', 'E', 'F', 'G'] {
        assert!(!observers(c).contains(&"test".to_owned()));
    }
}

#[test]
fn the_line_that_sets_the_label_sets_the_observer() {
    use crate::clients::ClientCheck;
    let s = Store::new();
    s.live(&['A']);
    s.client_label('A', ONE, "test", 1, ClientCheck::Ok);
    // A second, lower line for the same event wins, label and observer.
    s.label('A', Channel::UnixSocket, None);
    let t = s.trust(&eid('A'));
    assert_eq!(t.label, "local_unverified");
    assert_eq!(t.observers, vec!["local".to_owned()]);
}

#[test]
fn a_lesson_lists_the_distinct_observers_of_its_live_sources() {
    use crate::clients::ClientCheck;
    let s = Store::new();
    s.live(&['A', 'B', 'C', 'D']);
    s.client_label('A', ONE, "test", 1, ClientCheck::Ok);
    s.client_label('B', ONE, "test", 2, ClientCheck::Ok);
    s.client_label('C', TWO, "cursor", 1, ClientCheck::Ok);
    s.label('D', Channel::UnixSocket, None);
    s.inputs(
        "cyc_1",
        &lsn('A'),
        &[&eid('A'), &eid('B'), &eid('C'), &eid('D')],
    );
    let t = s.trust(&lsn('A'));
    assert_eq!(
        t.observers,
        vec![ONE.to_owned(), TWO.to_owned(), "local".to_owned()]
    );
    assert_eq!(t.sources, 4);
}

#[test]
fn depth_is_zero_for_an_event_and_one_more_than_the_deepest_source_for_a_lesson() {
    let s = Store::new();
    s.live(&['A', 'B', 'C']);
    for c in ['A', 'B', 'C'] {
        s.label(c, Channel::UnixSocket, None);
    }
    s.inputs("cyc_1", &lsn('A'), &[&eid('A')]);
    s.inputs("cyc_2", &lsn('B'), &[&eid('B'), &lsn('A')]);
    s.inputs("cyc_3", &lsn('C'), &[&eid('C'), &lsn('B'), &lsn('A')]);
    assert_eq!(s.trust(&eid('A')).depth, 0);
    assert_eq!(s.trust(&lsn('A')).depth, 1);
    assert_eq!(s.trust(&lsn('B')).depth, 2);
    assert_eq!(s.trust(&lsn('C')).depth, 3, "1 + the deepest, not the sum");
    // A lesson with no recorded source is still one step from observation.
    assert_eq!(s.trust(&lsn('Z')).depth, 1);
}

#[test]
fn depth_follows_only_the_latest_cycle() {
    let s = Store::new();
    s.live(&['A', 'B']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::UnixSocket, None);
    s.inputs("cyc_1", &lsn('A'), &[&eid('A')]);
    s.inputs("cyc_2", &lsn('B'), &[&lsn('A')]);
    assert_eq!(s.trust(&lsn('B')).depth, 2);
    s.inputs("cyc_3", &lsn('B'), &[&eid('B')]);
    assert_eq!(s.trust(&lsn('B')).depth, 1);
}

#[test]
fn a_cycle_written_by_hand_does_not_loop_the_depth() {
    let s = Store::new();
    s.live(&['A', 'B']);
    s.label('A', Channel::UnixSocket, None);
    s.label('B', Channel::UnixSocket, None);
    let line = |from: &str, to: &str| {
        format!(
            "{{\"schema_version\":\"provenance/1.0\",\"kind\":\"lesson_input\",\"from\":\"{from}\",\"to\":\"{to}\",\"cycle_id\":\"cyc_x\"}}\n"
        )
    };
    let ledger = [
        line(&eid('A'), &lsn('A')),
        line(&lsn('B'), &lsn('A')),
        line(&eid('B'), &lsn('B')),
        line(&lsn('A'), &lsn('B')),
    ]
    .concat();
    fs::write(s.root.provenance_ledger(), ledger).unwrap();
    // A reads B (2), B meets A again and stops there.
    assert_eq!(s.trust(&lsn('A')).depth, 2);
    assert_eq!(s.trust(&lsn('B')).depth, 2);
}

#[test]
fn relayed_is_set_only_for_a_registered_caller_that_observed_none_of_the_sources() {
    use crate::clients::ClientCheck;
    let s = Store::new();
    s.live(&['A', 'B']);
    s.client_label('A', ONE, "test", 1, ClientCheck::Ok);
    s.label('B', Channel::UnixSocket, None);
    s.inputs("cyc_1", &lsn('A'), &[&eid('A'), &eid('B')]);
    let index = TrustIndex::load(&s.root, NOW).unwrap();
    // No registered caller: never relayed.
    assert!(!index.trust_for(&eid('A'), None).relayed);
    assert!(!index.trust_of(&eid('A')).relayed);
    // Its own observation, and a lesson with one of its own sources.
    assert!(!index.trust_for(&eid('A'), Some(ONE)).relayed);
    assert!(!index.trust_for(&lsn('A'), Some(ONE)).relayed);
    // Another client recalls the same hits.
    assert!(index.trust_for(&eid('A'), Some(TWO)).relayed);
    assert!(index.trust_for(&lsn('A'), Some(TWO)).relayed);
    // A local event is relayed to any registered client.
    assert!(index.trust_for(&eid('B'), Some(ONE)).relayed);
    // The memo stays caller-free.
    assert!(!index.trust_of(&lsn('A')).relayed);
}

#[test]
fn registered_caller_reads_only_an_active_client() {
    let s = Store::new();
    let key = crate::clients::register(&s.root, "cursor", NOW).unwrap();
    assert_eq!(
        registered_caller(&s.root, Some("cursor")).as_deref(),
        Some(key.client_id.as_str())
    );
    assert_eq!(
        registered_caller(&s.root, Some(&key.client_id)).as_deref(),
        Some(key.client_id.as_str())
    );
    assert_eq!(registered_caller(&s.root, Some("claude-code")), None);
    assert_eq!(registered_caller(&s.root, Some("  ")), None);
    assert_eq!(registered_caller(&s.root, None), None);
    crate::clients::revoke(&s.root, "cursor", NOW + 1).unwrap();
    assert_eq!(registered_caller(&s.root, Some("cursor")), None);
}

#[test]
fn check_reports_lessons_resting_on_a_single_observer() {
    use crate::clients::ClientCheck;
    let s = Store::new();
    s.live(&['A', 'B', 'C', 'D', 'E']);
    s.client_label('A', ONE, "test", 1, ClientCheck::Ok);
    s.client_label('B', ONE, "test", 2, ClientCheck::Ok);
    s.client_label('C', TWO, "cursor", 1, ClientCheck::Ok);
    s.label('D', Channel::UnixSocket, None);
    s.label('E', Channel::UnixSocket, None);
    // A: two events, both from ONE. C: ONE and TWO. D: one local event.
    // E's lesson has no live source.
    s.lessons(&[('A', &[]), ('C', &[]), ('D', &[]), ('E', &[])]);
    s.inputs("cyc_1", &lsn('A'), &[&eid('A'), &eid('B')]);
    s.inputs("cyc_1", &lsn('C'), &[&eid('A'), &eid('C')]);
    s.inputs("cyc_1", &lsn('D'), &[&eid('D')]);
    s.inputs("cyc_1", &lsn('E'), &[&eid('Z')]);
    let report = check::check(&s.root, NOW).unwrap();
    assert_eq!(
        report.single_observer_lessons,
        vec![
            check::SingleObserver {
                lesson: lsn('A'),
                observer: ONE.to_owned(),
                sources: 2,
            },
            check::SingleObserver {
                lesson: lsn('D'),
                observer: "local".to_owned(),
                sources: 1,
            },
        ]
    );
    // Report only: never a fault.
    assert_eq!(report.faults(), 0, "{report:?}");
}

#[test]
fn recall_json_carries_observers_depth_and_relayed() {
    use crate::clients::ClientCheck;
    use crate::index::Layer;
    use crate::ingress::RecallIngress;
    let s = Store::new();
    s.live(&['A', 'B', 'C']);
    s.client_label('A', ONE, "test", 1, ClientCheck::Ok);
    s.client_label('B', TWO, "cursor", 1, ClientCheck::Ok);
    s.label('C', Channel::UnixSocket, None);
    s.inputs("cyc_1", &lsn('A'), &[&eid('A')]);
    s.inputs("cyc_2", &lsn('B'), &[&eid('B'), &lsn('A')]);
    let hit = |id: String, layer: Layer| crate::RecallResult {
        archived: false,
        lines: None,
        score: 1.0,
        bm25: 1.0,
        salience: 1.0,
        layer,
        content: "x".into(),
        timestamp_sec: 0,
        pain: 5.0,
        importance: 5.0,
        recurrence: 0,
        skill_action: "rust::eh".into(),
        source_harness: "test".into(),
        event_id: id,
    };
    let hits = || {
        vec![
            hit(eid('C'), Layer::Episodic),
            hit(lsn('A'), Layer::Semantic),
            hit(lsn('B'), Layer::Semantic),
        ]
    };
    let index = TrustIndex::load(&s.root, NOW).unwrap();
    let facts = |json: String| -> Vec<serde_json::Value> {
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                serde_json::json!([
                    h["trust"]["observers"],
                    h["trust"]["depth"],
                    h["trust"]["relayed"]
                ])
            })
            .collect()
    };
    // Event depth 0, lesson 1, lesson of a lesson 2. No caller: not relayed.
    assert_eq!(
        facts(RecallIngress::to_json_trusted(hits(), &index, None)),
        vec![
            serde_json::json!([["local"], 0, false]),
            serde_json::json!([[ONE], 1, false]),
            serde_json::json!([[ONE, TWO], 2, false]),
        ]
    );
    // As ONE: its own lesson is not relayed, and nor is one that rests on
    // it in part; the local event is.
    assert_eq!(
        facts(RecallIngress::to_json_trusted(hits(), &index, Some(ONE))),
        vec![
            serde_json::json!([["local"], 0, true]),
            serde_json::json!([[ONE], 1, false]),
            serde_json::json!([[ONE, TWO], 2, false]),
        ]
    );
    // As TWO: only the lesson with a source of its own is not relayed.
    assert_eq!(
        facts(RecallIngress::to_json_trusted(hits(), &index, Some(TWO))),
        vec![
            serde_json::json!([["local"], 0, true]),
            serde_json::json!([[ONE], 1, true]),
            serde_json::json!([[ONE, TWO], 2, false]),
        ]
    );
}

/// DMD-130: the filter keeps the first `k` hits at or above the minimum, in
/// rank order, and counts the hits it dropped before the last one kept.
#[test]
fn min_trust_filter_keeps_rank_order_and_counts_the_drops_before_the_last_kept() {
    use crate::collector::RecallResult;
    use crate::trust::filter::{apply, FILTERED_REASON};

    let s = Store::new();
    s.live(&['A', 'B', 'C', 'D', 'E']);
    s.label('A', Channel::Migration, None); // legacy
    s.label('B', Channel::UnixSocket, None); // local_unverified
    s.label('C', Channel::UnixSocket, Some("unknown")); // capped: unknown
    s.label('D', Channel::UnixSocket, None); // local_unverified
                                             // E has no label line: unknown.
    let index = TrustIndex::load(&s.root, NOW).unwrap();
    let hit = |c: char| RecallResult {
        archived: false,
        lines: None,
        score: 1.0,
        content: String::new(),
        timestamp_sec: 0,
        pain: 5.0,
        importance: 5.0,
        recurrence: 0,
        layer: crate::index::Layer::Episodic,
        skill_action: "rust::eh".into(),
        source_harness: "test".into(),
        bm25: 1.0,
        salience: 1.0,
        event_id: eid(c),
    };
    let ranked = || ['A', 'B', 'C', 'D', 'E'].map(hit).to_vec();
    let ids = |v: &[RecallResult]| v.iter().map(|r| r.event_id.clone()).collect::<Vec<_>>();

    // k = 1: A is dropped, B is kept, the scan stops.
    let (kept, f) = apply(ranked(), 1, Some(&index), Label::LocalUnverified);
    assert_eq!(ids(&kept), vec![eid('B')]);
    assert_eq!(
        (f.count, f.reason.as_str(), f.min_trust.as_str()),
        (1, FILTERED_REASON, "local_unverified")
    );

    // k = 5: fewer pass; every drop among the hits looked at counts.
    let (kept, f) = apply(ranked(), 5, Some(&index), Label::LocalUnverified);
    assert_eq!(ids(&kept), vec![eid('B'), eid('D')]);
    assert_eq!(f.count, 3);

    // `legacy` keeps A too; `unknown` keeps everything in order.
    let (kept, f) = apply(ranked(), 5, Some(&index), Label::Legacy);
    assert_eq!(ids(&kept), vec![eid('A'), eid('B'), eid('D')]);
    assert_eq!(f.count, 2);
    let (kept, f) = apply(ranked(), 5, Some(&index), Label::Unknown);
    assert_eq!(ids(&kept), ids(&ranked()));
    assert_eq!(f.count, 0);

    // A lesson reads its joined label: one legacy source keeps it below
    // local_unverified.
    s.lessons(&[('B', &['B'])]);
    s.inputs("cyc_1", &lsn('B'), &[&eid('A'), &eid('B')]);
    let index = TrustIndex::load(&s.root, NOW).unwrap();
    let mut lesson = hit('B');
    lesson.event_id = lsn('B');
    let (kept, f) = apply(vec![lesson], 5, Some(&index), Label::LocalUnverified);
    assert!(kept.is_empty());
    assert_eq!(f.count, 1);

    // A LESSONS.md that exists but does not parse leaves the lesson joins
    // incomplete: the filter fails closed and drops every hit, while plain
    // trust lookups still answer.
    std::fs::write(s.root.lessons_md(), "---\nnot a lessons file\n").unwrap();
    let index = TrustIndex::load(&s.root, NOW).unwrap();
    assert!(!index.complete());
    assert_eq!(
        index.trust_of(&eid('B')).label,
        Label::LocalUnverified.as_str()
    );
    let (kept, f) = apply(ranked(), 5, Some(&index), Label::Unknown);
    assert!(kept.is_empty());
    assert_eq!(f.count, 5);
}

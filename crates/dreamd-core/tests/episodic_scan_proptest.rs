//! Property and corpus tests for the episodic JSONL scan path (WEG-132).
//!
//! Exercises [`dreamd_core::episodic::assess_bytes`] with arbitrary byte
//! sequences and a fixed corpus of hand-edit failure modes: BOM prefixes,
//! missing trailing newlines, embedded NULs, invalid UTF-8, mid-line truncation,
//! trailing whitespace, and blank lines.
//!
//! Properties under test:
//! - `assess_bytes` never panics on any input.
//! - `clean_len` invariant: torn tail (if any) contains no `\n`.
//! - Mid-file `\n`-terminated garbage is counted as malformed, not ingested.
//! - `raw_lines` keeps every byte and agrees with `assess_bytes`; `patch_lines`
//!   with nothing to change is the identity (BZR-1234).

use std::collections::{HashMap, HashSet};

use chrono::DateTime;
use dreamd_core::episodic::{
    assess_bytes, patch_lines, raw_lines, EpisodicLogHealth, MALFORMED_LINE_NUMBERS_CAP,
};
use dreamd_protocol::{AgentLearning, EventId};
use proptest::prelude::*;

const NOW_SEC: i64 = 1751500800;
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

fn make_learning(n: u8, content: &str) -> AgentLearning {
    let c = char::from(CROCKFORD[n as usize % 32]);
    let raw = format!("evt_01ARZ3NDEKTSV4RRFFQ69G5FA{c}");
    AgentLearning {
        x_source: None,
        schema_version: "1.0.0".to_string(),
        id: EventId::parse(&raw).expect("valid EventId"),
        timestamp: DateTime::from_timestamp(NOW_SEC, 0).expect("valid ts"),
        pain: 5.0,
        importance: 6.0,
        pinned: false,
        skill_action: "rust::episodic".to_string(),
        source_harness: "test-harness".to_string(),
        content: content.to_string(),
    }
}

fn line_of(l: &AgentLearning) -> Vec<u8> {
    let mut s = serde_json::to_string(l).unwrap();
    s.push('\n');
    s.into_bytes()
}

/// Recompute `clean_len` from scan invariants for property checks.
fn clean_len_from_health(bytes: &[u8], health: &EpisodicLogHealth) -> usize {
    bytes.len() - health.torn_tail_bytes as usize
}

// ── Corpus: hand-edit failure modes ─────────────────────────────────────────

#[test]
fn corpus_bom_prefixed_line_is_malformed() {
    let good = make_learning(0, "kept");
    let mut bytes = line_of(&good);
    // UTF-8 BOM before a second (invalid) line.
    bytes.extend_from_slice(b"\xEF\xBB\xBF{not json}\n");
    let health = assess_bytes(&bytes);
    assert_eq!(health.valid_record_count, 1);
    assert_eq!(health.malformed_line_count, 1);
    assert_eq!(health.malformed_line_numbers, vec![2]);
    assert_eq!(health.torn_tail_bytes, 0);
}

#[test]
fn corpus_missing_trailing_newline_halts_at_torn_tail() {
    let good = make_learning(1, "kept");
    let mut bytes = line_of(&good);
    bytes.extend_from_slice(b"{\"schema_version\":\"1.0.0\",\"id\":\"evt_TRUNC");
    let health = assess_bytes(&bytes);
    assert_eq!(health.valid_record_count, 1);
    assert_eq!(health.malformed_line_count, 0);
    assert!(health.malformed_line_numbers.is_empty());
    assert!(health.torn_tail_bytes > 0);
}

#[test]
fn corpus_embedded_nul_midfile_is_malformed() {
    let good = make_learning(2, "before");
    let later = make_learning(3, "after");
    let mut bytes = line_of(&good);
    bytes.extend_from_slice(b"{\"id\":\"evt_NUL\0BAD\"}\n");
    bytes.extend_from_slice(&line_of(&later));
    let health = assess_bytes(&bytes);
    assert_eq!(health.valid_record_count, 2);
    assert_eq!(health.malformed_line_count, 1);
    assert_eq!(health.malformed_line_numbers, vec![2]);
}

#[test]
fn corpus_invalid_utf8_midfile_is_malformed() {
    let good = make_learning(4, "before");
    let later = make_learning(5, "after");
    let mut bytes = line_of(&good);
    bytes.extend_from_slice(b"\xFF\xFE{not utf8}\n");
    bytes.extend_from_slice(&line_of(&later));
    let health = assess_bytes(&bytes);
    assert_eq!(health.valid_record_count, 2);
    assert_eq!(health.malformed_line_count, 1);
    assert_eq!(health.malformed_line_numbers, vec![2]);
}

#[test]
fn corpus_truncated_mid_line_is_torn_tail() {
    let good = make_learning(6, "kept");
    let mut bytes = line_of(&good);
    bytes.extend_from_slice(b"{\"schema_version\":\"1.0.0\",\"id\":\"evt_");
    let health = assess_bytes(&bytes);
    assert_eq!(health.valid_record_count, 1);
    assert_eq!(health.malformed_line_count, 0);
    assert!(health.malformed_line_numbers.is_empty());
    assert!(health.torn_tail_bytes > 0);
}

#[test]
fn corpus_invalid_json_with_trailing_whitespace_is_malformed() {
    let good = make_learning(7, "before");
    let later = make_learning(8, "after");
    let mut bytes = line_of(&good);
    bytes.extend_from_slice(b"{not valid json}   \n");
    bytes.extend_from_slice(&line_of(&later));
    let health = assess_bytes(&bytes);
    assert_eq!(health.valid_record_count, 2);
    assert_eq!(health.malformed_line_count, 1);
    assert_eq!(health.malformed_line_numbers, vec![2]);
}

#[test]
fn corpus_blank_line_is_malformed() {
    let good = make_learning(9, "before");
    let later = make_learning(10, "after");
    let mut bytes = line_of(&good);
    bytes.push(b'\n'); // blank line
    bytes.extend_from_slice(&line_of(&later));
    let health = assess_bytes(&bytes);
    assert_eq!(health.valid_record_count, 2);
    assert_eq!(health.malformed_line_count, 1);
    assert_eq!(health.malformed_line_numbers, vec![2]);
}

#[test]
fn corpus_leading_whitespace_on_valid_json_is_accepted() {
    // serde_json accepts leading whitespace — this is not treated as malformed.
    let good = make_learning(11, "before");
    let later = make_learning(12, "after");
    let mut bytes = line_of(&good);
    let mut spaced = line_of(&later);
    spaced.insert(0, b' ');
    bytes.extend_from_slice(&spaced);
    let health = assess_bytes(&bytes);
    assert_eq!(health.valid_record_count, 2);
    assert_eq!(health.malformed_line_count, 0);
    assert!(health.malformed_line_numbers.is_empty());
}

// ── Strategies ──────────────────────────────────────────────────────────────

fn valid_line_strategy() -> impl Strategy<Value = Vec<u8>> {
    (any::<u8>(), any::<String>()).prop_map(|(n, content)| line_of(&make_learning(n, &content)))
}

fn jsonl_bytes_strategy() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        // Pure arbitrary bytes — the fuzz backbone.
        prop::collection::vec(any::<u8>(), 0..16_384),
        // Mix of valid lines and arbitrary line fragments.
        (
            prop::collection::vec(valid_line_strategy(), 0..8),
            prop::collection::vec(any::<u8>(), 0..512),
        )
            .prop_map(|(valid, tail)| {
                let mut bytes: Vec<u8> = valid.concat();
                bytes.extend(tail);
                bytes
            }),
        // Arbitrary bytes with a newline forced in every 64 bytes.
        prop::collection::vec(any::<u8>(), 0..4096).prop_map(|mut bytes| {
            for i in (0..bytes.len()).step_by(64) {
                bytes[i] = b'\n';
            }
            bytes
        }),
    ]
}

/// 512 cases per run. `PROPTEST_CASES` overrides it, which is how the nightly
/// workflow runs 1024; a fixed `with_cases(512)` would ignore that variable.
fn proptest_cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(proptest_cases()))]

    /// Core property: assess_bytes never panics and torn tail has no `\n`.
    #[test]
    fn scan_never_panics_and_torn_tail_has_no_newline(bytes in jsonl_bytes_strategy()) {
        let health = assess_bytes(&bytes);
        let clean_len = clean_len_from_health(&bytes, &health);

        // clean_len must not exceed file size.
        prop_assert!(clean_len <= bytes.len());

        // Torn tail (if any) must not contain a newline — otherwise scan should
        // have consumed it as a complete line.
        if health.torn_tail_bytes > 0 {
            let tail = &bytes[clean_len..];
            prop_assert!(
                !tail.contains(&b'\n'),
                "torn tail must not contain \\n; tail={tail:?}"
            );
        }

        // Counts never exceed the input length.
        prop_assert!(health.valid_record_count <= bytes.len());
        prop_assert!(health.malformed_line_count <= bytes.len());

        // Retained line numbers are capped, 1-indexed, and never exceed the
        // uncapped malformed count.
        prop_assert!(health.malformed_line_numbers.len() <= MALFORMED_LINE_NUMBERS_CAP);
        prop_assert!(health.malformed_line_numbers.len() <= health.malformed_line_count);
        prop_assert!(health.malformed_line_numbers.iter().all(|&n| n >= 1));
    }

    /// Valid lines interleaved with garbage: valid records survive, garbage is
    /// counted as malformed (not silently ingested).
    #[test]
    fn valid_lines_survive_interleaved_garbage(
        good_count in 1usize..4,
        garbage in prop::collection::vec(0u8..255u8, 1..128)
            .prop_filter("no embedded newlines", |g| !g.contains(&b'\n')),
    ) {
        let mut bytes = Vec::new();
        for i in 0..good_count {
            bytes.extend_from_slice(&line_of(&make_learning(i as u8, "ok")));
            if i + 1 < good_count {
                let mut bad = garbage.clone();
                bad.push(b'\n');
                bytes.extend_from_slice(&bad);
            }
        }

        let health = assess_bytes(&bytes);
        prop_assert_eq!(health.valid_record_count, good_count);
        if good_count > 1 {
            prop_assert_eq!(health.malformed_line_count, good_count - 1);
            // Garbage lines alternate with valid lines: 2, 4, 6, …
            let expected: Vec<usize> = (1..good_count)
                .map(|i| 2 * i)
                .take(MALFORMED_LINE_NUMBERS_CAP)
                .collect();
            prop_assert_eq!(health.malformed_line_numbers, expected);
        }
    }

    /// Concatenating every line's bytes gives the input back, and only the
    /// last line may lack its `\n`.
    #[test]
    fn raw_lines_concatenate_to_the_input(bytes in jsonl_bytes_strategy()) {
        let raw = raw_lines(&bytes);
        let concat: Vec<u8> = raw.iter().flat_map(|l| l.bytes.clone()).collect();
        prop_assert_eq!(&concat, &bytes);
        if let Some((_, init)) = raw.split_last() {
            prop_assert!(init.iter().all(|l| l.bytes.ends_with(b"\n")));
        }
    }

    /// `raw_lines` and `assess_bytes` classify every line the same way.
    #[test]
    fn raw_lines_agree_with_assess_bytes(bytes in jsonl_bytes_strategy()) {
        let raw = raw_lines(&bytes);
        let health = assess_bytes(&bytes);
        let parsed = raw.iter().filter(|l| l.parsed.is_some()).count();
        prop_assert_eq!(parsed, health.valid_record_count);
        let skipped = raw
            .iter()
            .filter(|l| l.parsed.is_none() && l.bytes.ends_with(b"\n"))
            .count();
        prop_assert_eq!(skipped, health.malformed_line_count);
        let torn = raw
            .last()
            .filter(|l| !l.bytes.ends_with(b"\n"))
            .map_or(0, |l| l.bytes.len() as u64);
        prop_assert_eq!(torn, health.torn_tail_bytes);
    }

    /// With nothing to pin or drop, the patch is the input, byte for byte.
    #[test]
    fn patch_with_nothing_is_the_identity(bytes in jsonl_bytes_strategy()) {
        let out = patch_lines(&raw_lines(&bytes), &HashMap::new(), &HashSet::new()).unwrap();
        prop_assert_eq!(out, bytes);
    }
}

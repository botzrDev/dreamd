//! Shared serde types for the dreamd HTTP API and on-disk JSONL records.
//!
//! This crate is the **parse/validate boundary** for wire and disk shapes:
//! [`EventId`], [`SkillAction`], and [`AgentLearning`]. It intentionally
//! depends only on `serde` and `chrono` — ULID minting and coordinator logic
//! live in `dreamd-core`.

#![deny(missing_docs)]

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Crockford base32 alphabet, the canonical ULID alphabet.
/// 32 chars, uppercase, excluding I, L, O, U.
const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Daemon-assigned event identifier. Wraps `evt_` + a 26-char Crockford
/// base32 ULID (canonical uppercase form). Constructed only via [`parse`].
///
/// `dreamd-protocol` does not depend on `ulid`; minting happens in
/// `dreamd-core` and rides in through `parse`. The newtype keeps malformed
/// ids unrepresentable across the wire and on disk.
///
/// Ordering is string order, which for canonical ULIDs is creation-time order,
/// because the Crockford alphabet is in ASCII order.
///
/// [`parse`]: EventId::parse
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventId(String);

/// Reason an [`EventId::parse`] call rejected its input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventIdParseError {
    reason: &'static str,
}

impl fmt::Display for EventIdParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid EventId: {}", self.reason)
    }
}

impl std::error::Error for EventIdParseError {}

impl EventId {
    /// Validate and wrap an `evt_<26-char Crockford ULID>` string.
    pub fn parse(s: &str) -> Result<Self, EventIdParseError> {
        let suffix = s.strip_prefix("evt_").ok_or(EventIdParseError {
            reason: "missing 'evt_' prefix",
        })?;
        let bytes = suffix.as_bytes();
        if bytes.len() != 26 {
            return Err(EventIdParseError {
                reason: "ULID suffix must be exactly 26 chars",
            });
        }
        for &b in bytes {
            if !CROCKFORD_ALPHABET.contains(&b) {
                return Err(EventIdParseError {
                    reason: "ULID suffix contains non-Crockford char",
                });
            }
        }
        Ok(Self(s.to_owned()))
    }

    /// Borrow the canonical `evt_<ULID>` string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for EventId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for EventId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        EventId::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Schema version stamped onto every persisted episodic record.
pub const RECORD_SCHEMA_VERSION: &str = "1.0.0";

/// Validated clustering key: lowercase `[a-z0-9_]` segments joined by `::`,
/// e.g. `rust::borrow_checker`. The dream cycle splits on `::` to sub-cluster.
///
/// Parse-only ingress validator — **not** a serde field on [`AgentLearning`].
///
/// # Validation seam (ARCHITECTURE.md §9)
///
/// * **Ingress** (HTTP `post_learn`, MCP `append_node`): call [`parse`], then
///   store the inner `String` on the learning before handing off to the
///   coordinator.
/// * **Coordinator / dream cycle / recall**: read the on-disk `String` as-is;
///   no re-validation. Legacy dotted keys (e.g. `rust.error_handling`) serde
///   cleanly but cluster as opaque monoliths; `dreamd migrate` has no
///   transform that rewrites them.
/// * **Removing this type** does not break serde of existing JSONL lines — it
///   only removes the ingress gate that rejects new invalid keys.
///
/// [`parse`]: SkillAction::parse
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillAction(String);

/// Reason a [`SkillAction::parse`] call rejected its input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillActionParseError {
    reason: &'static str,
}

impl fmt::Display for SkillActionParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid skill_action: {}", self.reason)
    }
}

impl std::error::Error for SkillActionParseError {}

impl SkillAction {
    /// Normalize then validate: trim → lowercase → collapse interior
    /// whitespace → spaces→`_` → split on `::` → each segment non-empty and
    /// `[a-z0-9_]+` → rejoin with `::`. Total ≤ 256 bytes.
    pub fn parse(s: &str) -> Result<Self, SkillActionParseError> {
        let lowercased = s.trim().to_lowercase();
        let normalised: String = lowercased.split_whitespace().collect::<Vec<_>>().join("_");
        if normalised.is_empty() {
            return Err(SkillActionParseError {
                reason: "empty after normalization",
            });
        }
        if normalised.len() > 256 {
            return Err(SkillActionParseError {
                reason: "exceeds 256 bytes",
            });
        }
        for seg in normalised.split("::") {
            if seg.is_empty() {
                return Err(SkillActionParseError {
                    reason: "empty segment (stray ':' or leading/trailing '::')",
                });
            }
            if !seg
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
            {
                return Err(SkillActionParseError {
                    reason: "segment contains characters outside [a-z0-9_]",
                });
            }
        }
        Ok(Self(normalised))
    }

    /// Borrow the validated, normalized clustering key.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume and return the inner `String` for storage on [`AgentLearning`].
    pub fn into_string(self) -> String {
        self.0
    }
}

/// Central episodic event record written to `AGENT_LEARNINGS.jsonl`.
///
/// Serialized as one JSON line per entry. The coordinator mints the [`EventId`]
/// at write time; any `id` on an inbound learning is overwritten.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AgentLearning {
    /// Forward-compatible schema tag. Always `"1.0.0"`; a bump needs a
    /// registered transform in `dreamd_core::migrate`.
    pub schema_version: String,
    /// Daemon-assigned event identifier (`evt_` + 26-char ULID). Overwritten
    /// by the coordinator on every append; callers may pass a placeholder.
    pub id: EventId,
    /// ISO 8601 / RFC 3339 timestamp of when the learning was captured.
    pub timestamp: DateTime<Utc>,
    /// 0.0..=10.0 subjective friction score from the agent's perspective.
    /// Higher values surface the learning more aggressively in recall.
    pub pain: f32,
    /// 0.0..=10.0 estimated long-term relevance. Feeds the salience formula
    /// together with `pain` and age decay.
    pub importance: f32,
    /// Sticky flag: pinned learnings survive dream-cycle pruning.
    #[serde(default)]
    pub pinned: bool,
    /// Clustering key (e.g., `"rust::borrow_checker"`). Validated and normalized
    /// at ingress via [`SkillAction`]; persisted as `String` so legacy dotted
    /// records and hand-edited JSONL deserialize without a custom deserializer.
    /// See ARCHITECTURE.md §9.
    pub skill_action: String,
    /// Which AI harness produced this learning (e.g., `"claude-code"`,
    /// `"cursor"`, `"cline"`). Used for provenance and cross-harness dedup.
    pub source_harness: String,
    /// Free-text body of the learning. Subject to the 4 KiB per-line hard cap
    /// enforced by the coordinator.
    pub content: String,
    /// SPEC v0.3 draft source pointer (DMD-11): the untouched source this
    /// note was written from. Recall checks it and reports a tier; nothing
    /// on the line is a tier. Absent on most lines and never serialized when
    /// `None`, so a line without one is byte-for-byte a v0.2 line.
    ///
    /// Read leniently: a value that is not a pointer this crate knows reads
    /// as `None` (the event loads, and recall reports it REPORTED). A writer
    /// validates with [`SourcePointer::validate`] before it appends.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_source"
    )]
    pub x_source: Option<Box<SourcePointer>>,
}

/// SPEC v0.3 draft `x_source`: a pointer to the bytes a note came from.
///
/// Serializes with `kind` first, then the fields in declaration order, the
/// shape SPEC.md shows. A pointer is a claim: [`Self::validate`] checks its
/// format, and only resolving it at recall says whether it holds.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SourcePointer {
    /// A span of a file in a commit of the project's git repository.
    Code {
        /// Full lowercase hex commit id: 40 characters (SHA-1) or 64 (SHA-256).
        commit: String,
        /// Repository-relative, `/`-separated, no `.`, `..` or empty segment.
        path: String,
        /// `"<start>-<end>"`, 1-based and inclusive.
        lines: String,
        /// Lowercase hex SHA-256 of the span's exact bytes at that commit.
        sha256: String,
    },
    /// Bytes in the local blob store, whole or a span of lines.
    Blob {
        /// Lowercase hex SHA-256 of the whole blob: its name in the store.
        sha256: String,
        /// The span the note relies on; absent means the whole blob.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lines: Option<String>,
    },
}

/// The most bytes a serialized `x_source` may take (SPEC v0.3 draft).
pub const MAX_SOURCE_POINTER_BYTES: usize = 512;

impl SourcePointer {
    /// Check the format rules SPEC v0.3 sets. `Err` carries one message
    /// naming the first rule broken. It says nothing about whether the
    /// pointer resolves.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Code {
                commit,
                path,
                lines,
                sha256,
            } => {
                if !(is_lower_hex(commit, 40) || is_lower_hex(commit, 64)) {
                    return Err(
                        "x_source.commit must be a full lowercase hex commit id (40 or 64 characters)"
                            .to_owned(),
                    );
                }
                if !source_path_ok(path) {
                    return Err("x_source.path must be relative to the repository root, use `/`, and have no empty, `.` or `..` segment".to_owned());
                }
                if parse_source_lines(lines).is_none() {
                    return Err(LINES_RULE.to_owned());
                }
                if !is_lower_hex(sha256, 64) {
                    return Err(SHA_RULE.to_owned());
                }
            }
            Self::Blob { sha256, lines } => {
                if !is_lower_hex(sha256, 64) {
                    return Err(SHA_RULE.to_owned());
                }
                if lines
                    .as_deref()
                    .is_some_and(|l| parse_source_lines(l).is_none())
                {
                    return Err(LINES_RULE.to_owned());
                }
            }
        }
        Ok(())
    }
}

const LINES_RULE: &str =
    "x_source.lines must be \"<start>-<end>\": 1-based, start <= end, no leading zeros";
const SHA_RULE: &str = "x_source.sha256 must be 64 lowercase hex characters";

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The SPEC v0.3 path rule for a code pointer.
pub fn source_path_ok(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.contains('\\')
        && p.split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Parse `"<start>-<end>"`: 1-based, inclusive, decimal with no leading
/// zeros, `start <= end`. `None` for anything else.
pub fn parse_source_lines(s: &str) -> Option<(usize, usize)> {
    let (a, b) = s.split_once('-')?;
    let num = |t: &str| {
        let digits = !t.is_empty() && t.bytes().all(|c| c.is_ascii_digit());
        if !digits || (t.len() > 1 && t.starts_with('0')) {
            return None;
        }
        t.parse::<usize>().ok()
    };
    let (start, end) = (num(a)?, num(b)?);
    (start >= 1 && start <= end).then_some((start, end))
}

/// Read `x_source` without ever failing the line: anything that is not a
/// pointer this crate knows reads as `None`.
fn lenient_source<'de, D>(deserializer: D) -> Result<Option<Box<SourcePointer>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Maybe {
        Known(SourcePointer),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Maybe::deserialize(deserializer)? {
        Maybe::Known(p) => Some(Box::new(p)),
        Maybe::Other(_) => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Canonical ULID example from the ULID spec — all uppercase Crockford.
    const SAMPLE_ULID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

    #[test]
    fn event_id_parse_round_trip() {
        let raw = format!("evt_{SAMPLE_ULID}");
        let id = EventId::parse(&raw).expect("parse");
        assert_eq!(id.as_str(), raw);
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, format!("\"{raw}\""));
        let back: EventId = serde_json::from_str(&json).unwrap();
        assert_eq!(back, id);
    }

    #[test]
    fn event_id_rejects_missing_prefix() {
        assert!(EventId::parse(SAMPLE_ULID).is_err());
    }

    #[test]
    fn event_id_rejects_bad_length() {
        assert!(EventId::parse("evt_TOOSHORT").is_err());
        assert!(EventId::parse(&format!("evt_{SAMPLE_ULID}X")).is_err());
    }

    #[test]
    fn event_id_rejects_non_crockford_chars() {
        assert!(EventId::parse("evt_01arz3ndektsv4rrffq69g5fav").is_err());
        assert!(EventId::parse("evt_IIIIIIIIIIIIIIIIIIIIIIIIII").is_err());
    }

    #[test]
    fn event_id_deserialize_rejects_invalid() {
        let bad = "\"evt_not-a-ulid\"";
        let r: Result<EventId, _> = serde_json::from_str(bad);
        assert!(r.is_err());
    }

    #[test]
    fn event_id_order_is_ulid_order() {
        let ids: Vec<EventId> = ["FA9", "FAA", "FAZ", "FB0"]
            .iter()
            .map(|tail| EventId::parse(&format!("evt_01ARZ3NDEKTSV4RRFFQ69G5{tail}")).unwrap())
            .collect();
        for pair in ids.windows(2) {
            assert!(pair[0] < pair[1], "{} < {}", pair[0], pair[1]);
        }
    }

    #[test]
    fn agent_learning_json_round_trip() {
        let id = EventId::parse(&format!("evt_{SAMPLE_ULID}")).unwrap();
        let original = AgentLearning {
            x_source: None,
            schema_version: "1.0.0".to_string(),
            id: id.clone(),
            timestamp: DateTime::parse_from_rfc3339("2026-05-13T08:38:00Z")
                .unwrap()
                .with_timezone(&Utc),
            pain: 7.5,
            importance: 8.25,
            pinned: true,
            skill_action: "rust::cargo::test".to_string(),
            source_harness: "claude-code".to_string(),
            content: "round-trip body".to_string(),
        };

        let encoded = serde_json::to_string(&original).expect("serialize");
        let decoded: AgentLearning = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(original, decoded);
        assert_eq!(decoded.id, id);
    }

    #[test]
    fn skill_action_accepts_valid() {
        assert_eq!(
            SkillAction::parse("rust::tokio").unwrap().as_str(),
            "rust::tokio"
        );
        assert_eq!(SkillAction::parse("rust").unwrap().as_str(), "rust");
        assert_eq!(
            SkillAction::parse("rust::borrow_checker").unwrap().as_str(),
            "rust::borrow_checker"
        );
    }

    #[test]
    fn skill_action_normalises_case_and_whitespace() {
        assert_eq!(
            SkillAction::parse("  Rust Tokio  ").unwrap().as_str(),
            "rust_tokio"
        );
    }

    #[test]
    fn legacy_dotted_skill_action_deserializes_without_skill_action_type() {
        // ARCHITECTURE.md §9: on-disk String accepts pre-migration dotted keys;
        // SkillAction is ingress-only and is not involved in serde.
        let json = r#"{
            "schema_version": "1.0.0",
            "id": "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "timestamp": "2026-01-01T00:00:00Z",
            "pain": 5.0,
            "importance": 5.0,
            "pinned": false,
            "skill_action": "rust.error_handling",
            "source_harness": "test",
            "content": "legacy dotted key"
        }"#;
        let learning: AgentLearning = serde_json::from_str(json).expect("deserialize");
        assert_eq!(learning.skill_action, "rust.error_handling");
        assert!(SkillAction::parse(&learning.skill_action).is_err());
    }

    #[test]
    fn skill_action_rejects_invalid() {
        assert!(SkillAction::parse("rust.tokio").is_err());
        assert!(SkillAction::parse("rust/borrow-checker").is_err());
        assert!(SkillAction::parse("rust::").is_err());
        assert!(SkillAction::parse("::rust").is_err());
        assert!(SkillAction::parse("rust:tokio").is_err());
        assert!(SkillAction::parse("").is_err());
        assert!(SkillAction::parse("   ").is_err());
        assert!(SkillAction::parse(&"a".repeat(257)).is_err());
    }
}

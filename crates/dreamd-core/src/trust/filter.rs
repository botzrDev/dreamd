//! The minimum-trust filter on recall (DMD-130).
//!
//! A recall that names a minimum label leaves out every hit whose computed
//! label ([`super::TrustIndex::trust_of`]) ranks below it, and says how many
//! it left out in a top-level `filtered` object. With no minimum, recall is
//! unchanged: same hits, same order, no `filtered` key.
//!
//! The filter runs before top-k: the recall looks at up to [`SCAN`] ranked
//! hits, keeps the first `k` at or above the minimum, and counts the hits it
//! dropped on the way. So `k` hits come back whenever that many pass among the
//! top [`SCAN`].
//!
//! A label says which channel a memory came through, not that it is true.
//! The filter only reads labels: it never changes one, never refuses a
//! write, and the caller (`client=`, not MAC-proved) plays no part in it.
//! When the label inputs cannot be read, every hit is left out: the caller
//! asked for a minimum, and an unlabelled hit cannot be shown to meet it.

use serde::{Deserialize, Serialize};

use crate::collector::RecallResult;
use crate::ingress::MAX_RECALL_K;
use crate::labels::Label;

use super::TrustIndex;

/// `filtered.reason` for hits below the recall's `min_trust`.
pub const FILTERED_REASON: &str = "below_min_trust";

/// How many ranked hits a filtered recall looks at: [`MAX_RECALL_K`].
pub const SCAN: usize = MAX_RECALL_K as usize;

/// The `filtered` object on a recall response with a `min_trust`. Present,
/// count 0 included, whenever the request named a minimum; absent otherwise.
/// Field order is the key order on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filtered {
    /// Hits left out because their label ranks below `min_trust`, among
    /// those ranked above the last hit returned (or among every hit looked
    /// at, when fewer than `k` passed). Per query.
    pub count: u64,
    /// Always [`FILTERED_REASON`].
    pub reason: String,
    /// The minimum the request named.
    pub min_trust: String,
}

/// The label a `min_trust` value names. The error names the value and lists
/// every label, lowest first: the HTTP 400 body, the MCP -32602 message and
/// the CLI's `--min-trust` error.
pub fn parse_min_trust(name: &str) -> Result<Label, String> {
    Label::from_name(name.trim()).ok_or_else(|| {
        let all: Vec<&str> = Label::ALL.iter().map(|l| l.as_str()).collect();
        format!(
            "min_trust: unknown label \"{name}\"; use one of {}",
            all.join(", ")
        )
    })
}

/// How many hits to search for: `k` with no minimum, else [`SCAN`].
#[must_use]
pub fn search_k(k: usize, min: Option<Label>) -> usize {
    if min.is_some() {
        SCAN.max(k)
    } else {
        k
    }
}

/// Keep the first `k` of `results` (ranked, best first) whose label ranks at
/// or above `min`, and count the hits dropped before the last one kept.
/// With no `index`, or an index whose inputs were not all read
/// ([`TrustIndex::complete`]), every hit is dropped. Pure apart from the
/// index's memo.
#[must_use]
pub fn apply(
    results: Vec<RecallResult>,
    k: usize,
    index: Option<&TrustIndex>,
    min: Label,
) -> (Vec<RecallResult>, Filtered) {
    let index = index.filter(|ix| ix.complete());
    let mut kept = Vec::with_capacity(k.min(results.len()));
    let mut count = 0u64;
    for hit in results {
        if kept.len() == k {
            break;
        }
        let passes = index.is_some_and(|ix| ix.trust_of(&hit.event_id).rank >= min.rank());
        if passes {
            kept.push(hit);
        } else {
            count += 1;
        }
    }
    (
        kept,
        Filtered {
            count,
            reason: FILTERED_REASON.to_owned(),
            min_trust: min.as_str().to_owned(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(id: &str) -> RecallResult {
        RecallResult {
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
            event_id: id.into(),
        }
    }

    #[test]
    fn parse_takes_every_label_and_names_a_bad_one() {
        for label in Label::ALL {
            assert_eq!(parse_min_trust(label.as_str()), Ok(label));
        }
        assert_eq!(parse_min_trust(" legacy "), Ok(Label::Legacy));
        let err = parse_min_trust("trusted").unwrap_err();
        assert_eq!(
            err,
            "min_trust: unknown label \"trusted\"; use one of unknown, legacy, \
             local_unverified, registered_client, daemon"
        );
    }

    #[test]
    fn search_k_widens_only_with_a_minimum() {
        assert_eq!(search_k(5, None), 5);
        assert_eq!(search_k(5, Some(Label::Unknown)), SCAN);
        assert_eq!(search_k(0, Some(Label::Legacy)), SCAN);
    }

    #[test]
    fn no_index_drops_every_hit() {
        let (kept, f) = apply(vec![hit("evt_1"), hit("evt_2")], 5, None, Label::Unknown);
        assert!(kept.is_empty());
        assert_eq!(f.count, 2);
        assert_eq!(f.reason, FILTERED_REASON);
        assert_eq!(f.min_trust, "unknown");
    }

    #[test]
    fn k_zero_keeps_and_counts_nothing() {
        let (kept, f) = apply(vec![hit("evt_1")], 0, None, Label::Daemon);
        assert!(kept.is_empty());
        assert_eq!(f.count, 0);
    }
}

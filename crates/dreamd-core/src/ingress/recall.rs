//! Recall ingress — shared recall-result → wire JSON mapping.

use crate::RecallResult;

use super::wire::{CitationJson, RecallMeta, RecallResponse, RecallResultJson};

/// Shared recall ingress: map in-memory recall hits to the canonical wire shape.
pub struct RecallIngress;

impl RecallIngress {
    /// Set each hit's `trust` from `index` (DMD-251). Labels only: the hits,
    /// their order and every other field stay as they are. `caller` is the
    /// id of the active registered client recalling, if any; it sets each
    /// hit's `relayed` (DMD-254).
    pub fn with_trust(
        mut resp: RecallResponse,
        index: &crate::trust::TrustIndex,
        caller: Option<&str>,
    ) -> RecallResponse {
        for hit in &mut resp.results {
            hit.trust = Some(index.trust_for(&hit.id, caller));
        }
        resp
    }

    /// Set each hit's `tier` and `x_source` from `sources` (DMD-11). The
    /// hits, their order and every other field stay as they are.
    pub fn with_sources(
        mut resp: RecallResponse,
        sources: &crate::sources::SourceIndex,
    ) -> RecallResponse {
        let resolved = sources.resolve_hits(
            resp.results
                .iter()
                .map(|h| (h.id.as_str(), h.lines.as_deref())),
        );
        for (hit, r) in resp.results.iter_mut().zip(resolved) {
            hit.tier = Some(r.tier);
            hit.x_source = r.pointer;
            hit.truncated = r.truncated;
        }
        resp
    }

    /// [`Self::to_json`] with each hit's `trust` from `index`, as `caller`
    /// sees it.
    pub fn to_json_trusted(
        results: Vec<RecallResult>,
        index: &crate::trust::TrustIndex,
        caller: Option<&str>,
    ) -> String {
        let resp = Self::with_trust(Self::map_results(results), index, caller);
        serde_json::to_string(&resp).unwrap_or_else(|_| r#"{"results":[]}"#.to_string())
    }

    /// [`Self::to_json_with_citations`] with each hit's `trust` from `index`.
    pub fn to_json_with_citations_trusted(
        results: Vec<RecallResult>,
        now_sec: i64,
        index: &crate::trust::TrustIndex,
        caller: Option<&str>,
    ) -> String {
        let citations = results
            .iter()
            .map(|r| Self::map_citation(r, now_sec))
            .collect();
        let mut resp = Self::with_trust(Self::map_results(results), index, caller);
        resp.citations = Some(citations);
        serde_json::to_string(&resp).unwrap_or_else(|_| r#"{"results":[]}"#.to_string())
    }

    /// Map recall engine results to the canonical `{"results":[…]}` response body.
    pub fn map_results(results: Vec<RecallResult>) -> RecallResponse {
        RecallResponse {
            results: results.into_iter().map(Self::map_one).collect(),
            citations: None,
            withheld: None,
            filtered: None,
        }
    }

    /// The recall body with every optional part: `citations` when
    /// `explain_at` is the recall's clock reading, each hit's `trust` from
    /// `index` as `caller` sees it, the `withheld` count (DMD-129) and the
    /// `filtered` count of a `min_trust` recall (DMD-130), and each hit's
    /// `tier` and `x_source` from `sources` (DMD-11).
    #[allow(clippy::too_many_arguments)]
    pub fn to_json_full(
        results: Vec<RecallResult>,
        explain_at: Option<i64>,
        index: Option<&crate::trust::TrustIndex>,
        sources: Option<&crate::sources::SourceIndex>,
        caller: Option<&str>,
        withheld: Option<crate::review::Withheld>,
        filtered: Option<crate::trust::filter::Filtered>,
    ) -> String {
        let citations = explain_at.map(|now_sec| {
            results
                .iter()
                .map(|r| Self::map_citation(r, now_sec))
                .collect()
        });
        let mut resp = Self::map_results(results);
        if let Some(index) = index {
            resp = Self::with_trust(resp, index, caller);
        }
        if let Some(sources) = sources {
            resp = Self::with_sources(resp, sources);
        }
        resp.citations = citations;
        resp.withheld = withheld;
        resp.filtered = filtered;
        serde_json::to_string(&resp).unwrap_or_else(|_| r#"{"results":[]}"#.to_string())
    }

    /// Serialize recall results to the canonical JSON string (HTTP + MCP local).
    /// Each hit carries `id`, its first key: the document's stored id
    /// (`RecallResult::event_id`), unchanged.
    ///
    /// No `citations` key — callers that need the factor breakdown use
    /// [`Self::to_json_with_citations`] instead.
    pub fn to_json(results: Vec<RecallResult>) -> String {
        let resp = Self::map_results(results);
        serde_json::to_string(&resp).unwrap_or_else(|_| r#"{"results":[]}"#.to_string())
    }

    /// Serialize recall results with a `citations` array added alongside
    /// `results`, in the same order. `now_sec` is the same clock reading used
    /// to run the recall query.
    ///
    /// `GET /api/v1/recall?explain=1` only — every other caller, including
    /// MCP `search_nodes`, uses [`Self::to_json`].
    pub fn to_json_with_citations(results: Vec<RecallResult>, now_sec: i64) -> String {
        let citations = results
            .iter()
            .map(|r| Self::map_citation(r, now_sec))
            .collect();
        let mut resp = Self::map_results(results);
        resp.citations = Some(citations);
        serde_json::to_string(&resp).unwrap_or_else(|_| r#"{"results":[]}"#.to_string())
    }

    fn map_citation(r: &RecallResult, now_sec: i64) -> CitationJson {
        CitationJson {
            id: r.event_id.clone(),
            score: r.score,
            bm25_component: r.bm25,
            salience_component: r.salience,
            layer: r.layer.as_str().to_owned(),
            snippet: r.content.clone(),
            age_days: crate::salience::age_days(now_sec, r.timestamp_sec as i64),
            pain: r.pain,
            importance: r.importance,
            recurrence: crate::salience::dampen_recurrence(r.recurrence),
        }
    }

    fn map_one(r: RecallResult) -> RecallResultJson {
        RecallResultJson {
            // The stored id exactly as indexed, for an event or a lesson.
            id: r.event_id,
            score: r.score,
            bm25: r.bm25,
            salience: r.salience,
            // Stable wire token — use Layer::as_str, not Debug formatting.
            source: r.layer.as_str().to_owned(),
            content: r.content,
            metadata: RecallMeta {
                timestamp_sec: r.timestamp_sec,
                pain: r.pain,
                importance: r.importance,
                recurrence: r.recurrence,
                skill_action: r.skill_action,
                source_harness: r.source_harness,
            },
            trust: None,
            tier: None,
            x_source: None,
            truncated: None,
            archived: r.archived,
            lines: r.lines,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::index::Layer;

    use super::*;

    #[test]
    fn map_results_sets_source_and_metadata() {
        let resp = RecallIngress::map_results(vec![RecallResult {
            archived: false,
            lines: None,
            score: 1.5,
            bm25: 0.8,
            salience: 1.2,
            layer: Layer::Episodic,
            content: "rust tokio".to_string(),
            timestamp_sec: 1_700_000_000,
            pain: 7.0,
            importance: 8.0,
            recurrence: 2,
            skill_action: "rust::tokio::async".to_string(),
            source_harness: "cursor".to_string(),
            event_id: "evt_test".to_string(),
        }]);

        assert_eq!(resp.results.len(), 1);
        let r = &resp.results[0];
        assert_eq!(r.source, "episodic");
        assert_eq!(r.content, "rust tokio");
        assert_eq!(r.metadata.timestamp_sec, 1_700_000_000);
        assert_eq!(r.metadata.recurrence, 2);
        assert_eq!(r.metadata.skill_action, "rust::tokio::async");
        assert_eq!(r.metadata.source_harness, "cursor");
    }

    /// BZR-1468 test 1: the hit's stored id is its first key, exact bytes.
    #[test]
    fn to_json_puts_the_stored_id_first() {
        let json = RecallIngress::to_json(vec![RecallResult {
            archived: false,
            lines: None,
            score: 1.5,
            bm25: 0.8,
            salience: 1.2,
            layer: Layer::Episodic,
            content: "rust tokio".to_string(),
            timestamp_sec: 1_700_000_000,
            pain: 7.0,
            importance: 8.0,
            recurrence: 2,
            skill_action: "rust::tokio::async".to_string(),
            source_harness: "cursor".to_string(),
            event_id: "evt_test".to_string(),
        }]);
        assert_eq!(
            json,
            r#"{"results":[{"id":"evt_test","score":1.5,"bm25":0.8,"salience":1.2,"source":"episodic","content":"rust tokio","metadata":{"timestamp_sec":1700000000,"pain":7.0,"importance":8.0,"recurrence":2,"skill_action":"rust::tokio::async","source_harness":"cursor"}}]}"#
        );
    }

    /// BZR-1468 test 2: a lesson's `lsn_` id and an empty id come back as
    /// stored, and the empty one is still serialized.
    #[test]
    fn to_json_keeps_lesson_and_empty_ids_as_stored() {
        let lesson = RecallResult {
            layer: Layer::Semantic,
            event_id: "lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string(),
            ..sample_result()
        };
        let empty = RecallResult {
            layer: Layer::Episodic,
            event_id: String::new(),
            ..sample_result()
        };
        let json = RecallIngress::to_json(vec![lesson, empty]);
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        let results = value["results"].as_array().expect("results array");
        assert_eq!(results.len(), 2, "{json}");
        assert_eq!(
            results[0]["id"], "lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "a lesson hit keeps its stored lsn_ id: {json}"
        );
        let second = results[1].as_object().expect("hit object");
        assert!(
            second.contains_key("id"),
            "an empty id is still serialized: {json}"
        );
        assert_eq!(second["id"], "", "{json}");
    }

    /// BZR-1468 test 3: with `explain=1`, each hit's `id` equals its
    /// citation's, in order.
    #[test]
    fn to_json_with_citations_ids_match_results() {
        let first = RecallResult {
            event_id: "evt_01ARZ3NDEKTSV4RRFFQ69G5FA1".to_string(),
            ..sample_result()
        };
        let second = RecallResult {
            event_id: "evt_01ARZ3NDEKTSV4RRFFQ69G5FA2".to_string(),
            ..sample_result()
        };
        let json = RecallIngress::to_json_with_citations(vec![first, second], 1_700_100_000);
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        let results = value["results"].as_array().expect("results array");
        let citations = value["citations"].as_array().expect("citations array");
        assert_eq!(results.len(), 2, "{json}");
        assert_eq!(citations.len(), 2, "{json}");
        for (i, (hit, citation)) in results.iter().zip(citations).enumerate() {
            assert_eq!(
                hit["id"], citation["id"],
                "results[{i}].id must equal citations[{i}].id: {json}"
            );
        }
        assert_eq!(results[0]["id"], "evt_01ARZ3NDEKTSV4RRFFQ69G5FA1", "{json}");
        assert_eq!(results[1]["id"], "evt_01ARZ3NDEKTSV4RRFFQ69G5FA2", "{json}");
    }

    fn sample_result() -> RecallResult {
        RecallResult {
            archived: false,
            lines: None,
            score: 1.5,
            bm25: 0.8,
            salience: 1.2,
            layer: Layer::Semantic,
            content: "rust tokio full text, not truncated".to_string(),
            timestamp_sec: 1_700_000_000,
            pain: 7.0,
            importance: 8.0,
            recurrence: 2,
            skill_action: "rust::tokio::async".to_string(),
            source_harness: "cursor".to_string(),
            event_id: "evt_citation_test".to_string(),
        }
    }

    #[test]
    fn to_json_has_no_citations_key() {
        let json = RecallIngress::to_json(vec![sample_result()]);
        assert!(
            !json.contains("citations"),
            "to_json must not emit a citations key: {json}"
        );
    }

    #[test]
    fn to_json_with_citations_matches_results_order_and_factors() {
        let now_sec: i64 = 1_700_100_000;
        let r = sample_result();
        let expected_age_days = (now_sec - r.timestamp_sec as i64) as f64 / 86_400.0;

        let json = RecallIngress::to_json_with_citations(vec![r], now_sec);
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");

        let results = value["results"].as_array().expect("results array");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["source"], "semantic");
        assert!(
            results[0].get("layer").is_none(),
            "results[0] must not carry a layer key"
        );

        let citations = value["citations"].as_array().expect("citations array");
        assert_eq!(citations.len(), 1);
        let c = &citations[0];
        assert_eq!(c["id"], "evt_citation_test");
        assert_eq!(c["layer"], results[0]["source"]);
        assert_eq!(c["age_days"].as_f64().unwrap(), expected_age_days);
        assert_eq!(c["pain"].as_f64().unwrap(), 7.0);
        assert_eq!(c["importance"].as_f64().unwrap(), 8.0);
        assert_eq!(c["recurrence"].as_f64(), Some(1.25));
        assert_eq!(results[0]["metadata"]["recurrence"].as_u64(), Some(2));
        assert_eq!(c["bm25_component"].as_f64().unwrap(), 0.8);
        assert_eq!(c["salience_component"].as_f64().unwrap(), 1.2);
        assert_eq!(
            c["snippet"].as_str().unwrap(),
            "rust tokio full text, not truncated"
        );
    }

    /// BZR-1237: a hit dated after `now` reports the age the score used (0),
    /// while `pain` stays the stored value.
    #[test]
    fn citation_age_days_is_floored_at_zero() {
        let now_sec: i64 = 1_700_100_000;
        let r = RecallResult {
            timestamp_sec: (now_sec + 30 * 86_400) as u64,
            ..sample_result()
        };

        let json = RecallIngress::to_json_with_citations(vec![r], now_sec);
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");

        let citations = value["citations"].as_array().expect("citations array");
        assert_eq!(citations[0]["age_days"].as_f64().unwrap(), 0.0);
        assert_eq!(citations[0]["pain"].as_f64().unwrap(), 7.0);
    }
}

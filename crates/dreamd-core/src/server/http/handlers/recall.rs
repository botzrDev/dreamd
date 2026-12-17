//! `GET /api/v1/recall` — BM25 × salience search over the project index.

use axum::extract::{Extension, RawQuery, State};
use axum::response::IntoResponse;

use crate::collector::RecallExclusion;
use crate::ingress::{
    k_too_large_message, query_too_long_message, RecallIngress, MAX_RECALL_K,
    MAX_RECALL_QUERY_BYTES,
};
use crate::recurrence::RecallReader;
use crate::registry::ProjectEntry;

use super::super::router::{error_400, error_500};
use super::super::state::AppState;
use super::super::types::RecallParams;

/// HTTP sibling of `crate::memory_store::recall_to_json` that also takes the
/// `exclude=` ids (BZR-194) and, on `explain=1`, adds a `citations` array
/// (BZR-198). Kept out of `memory_store.rs` since it has exactly one caller:
/// this handler. With no `exclude` and no `explain` the body is byte-identical
/// to `recall_to_json`.
#[allow(clippy::too_many_arguments)] // the recall inputs plus the mode (DMD-10)
fn recall_to_json_excluding(
    reader: &RecallReader,
    root: &crate::layout::AgentRoot,
    params: &RecallParams,
    k: u32,
    exclusion: &RecallExclusion,
    now_sec: i64,
    min_trust: Option<crate::labels::Label>,
    mode: crate::RecallMode,
) -> tantivy::Result<String> {
    let (query, explain, client) = (
        params.q.as_str(),
        params.explain_requested(),
        params.client.as_deref(),
    );
    let (_, schema_fields) = crate::index::build_schema();
    let results = crate::collector::recall_in_mode(
        reader,
        root,
        &schema_fields,
        query,
        crate::trust::filter::search_k(k as usize, min_trust),
        exclusion,
        now_sec,
        mode,
    )?;
    // DMD-251: each hit's trust label, computed now and never stored. A
    // label never fails a recall: without its inputs the hits go out bare.
    let trust = match crate::trust::cached(root, now_sec) {
        Ok(index) => Some(index),
        Err(e) => {
            tracing::warn!(error = %e, "recall: trust labels could not be computed");
            None
        }
    };
    // DMD-254: the caller is the active registered client `client=` names,
    // or none. It only sets `relayed`.
    let caller = trust
        .as_ref()
        .and_then(|_| crate::trust::registered_caller(root, client));
    let caller = caller.as_deref();
    // DMD-130: with a minimum, keep the first `k` hits at or above it.
    let (results, filtered) = match min_trust {
        Some(min) => {
            let (kept, filtered) =
                crate::trust::filter::apply(results, k as usize, trust.as_deref(), min);
            (kept, Some(filtered))
        }
        None => (results, None),
    };
    // DMD-129: how many lessons are held for review, never served.
    let withheld = crate::review::withheld(root);
    // DMD-11: each hit's source tier, computed now and never stored. A
    // tier never fails a recall: without the log the hits go out bare.
    let sources = match crate::sources::cached(root) {
        Ok(sources) => Some(sources),
        Err(e) => {
            tracing::warn!(error = %e, "recall: source tiers could not be computed");
            None
        }
    };
    Ok(RecallIngress::to_json_full(
        results,
        explain.then_some(now_sec),
        trust.as_deref(),
        sources.as_deref(),
        caller,
        withheld,
        filtered,
    ))
}

/// `GET /api/v1/recall` — BM25 × salience search over the project index.
///
/// # Headers
/// * `X-Agent-Root` (required)
///
/// # Query
/// * `q` (required) — search string
/// * `k` (optional, default [`crate::ingress::DEFAULT_RECALL_K`]) — max
///   results, at most [`MAX_RECALL_K`] (DRM-109)
/// * `explain` (optional) — exact value `1` adds a `citations` array; any
///   other value, including absent, omits it
/// * `exclude` (optional, repeatable) — drop this `event_id` before top-k
///   (BZR-194). Citations cover the filtered hits. No cluster parameter.
/// * `client` (optional) — the registered client id or name making this
///   recall (DMD-254). Sets each hit's `trust.relayed`; never filters.
/// * `min_trust` (optional) — a trust label name (DMD-130). Hits whose
///   label ranks below it are left out before top-k, and a top-level
///   `filtered: {count, reason, min_trust}` says how many.
/// * `mode` (optional) — `exact` ranks by BM25 alone, with no recency term,
///   and also searches the decay archive; an archived hit carries
///   `archived: true` (DMD-10). `default` or absent: recall is unchanged.
///
/// # Responses
/// * `200` — `{"results":[{"id","score","bm25","salience","source","content","metadata":{…}}]}`,
///   plus `"citations":[…]` when `explain=1`
/// * `400` — `q` missing, `k` not an unsigned integer, `k` over
///   [`MAX_RECALL_K`] (`{"error": k_too_large_message()}`), a
///   `min_trust` that names no label, or a `mode` other than `default` or
///   `exact`
/// * `414` — `q` over [`MAX_RECALL_QUERY_BYTES`] once decoded (BZR-1301)
/// * `500` — the index could not be opened or searched
pub(crate) async fn get_recall(
    State(state): State<AppState>,
    Extension(entry): Extension<ProjectEntry>,
    RawQuery(raw): RawQuery,
) -> axum::response::Response {
    let params = match RecallParams::from_query(raw.as_deref().unwrap_or("")) {
        Ok(p) => p,
        Err(e) => return error_400(&format!("Failed to deserialize query string: {e}")),
    };
    // The shared limit (BZR-1301). `params.q` is decoded, so this counts the
    // same bytes the daemon client counts before it sends.
    if params.q.len() > MAX_RECALL_QUERY_BYTES {
        return (
            axum::http::StatusCode::URI_TOO_LONG,
            axum::Json(serde_json::json!({ "error": query_too_long_message() })),
        )
            .into_response();
    }
    // The shared `k` limit (DRM-109), with the message both MCP stores give.
    let k = params.k_or_default();
    if k > MAX_RECALL_K {
        return error_400(&k_too_large_message());
    }
    // DMD-130: an unknown label name is refused before the search.
    let min_trust = match params.min_trust.as_deref() {
        Some(name) => match crate::trust::filter::parse_min_trust(name) {
            Ok(label) => Some(label),
            Err(msg) => return error_400(&msg),
        },
        None => None,
    };
    // DMD-10: an unknown mode is refused before the search.
    let mode = match params.mode.as_deref() {
        Some(text) => match crate::RecallMode::parse(text) {
            Ok(mode) => mode,
            Err(msg) => return error_400(&msg),
        },
        None => crate::RecallMode::Default,
    };
    let now_sec = chrono::Utc::now().timestamp();

    // Resolve the reader for this project: the pinned primary handle when this
    // is the daemon's booted project (so recall sees the coordinator's live
    // appends, WEG-264), else the index of the project's lazily-opened
    // runtime (`AppState::runtimes`). Every part is an Arc-backed clone, so the
    // `runtimes` mutex is never held across the flush or the Tantivy search.
    //
    // DRM-95: a check that finds the store replaced retires that runtime, so
    // the second call reopens the project. One retry only.
    let root = std::path::Path::new(&entry.root);
    let target = match state.recall_target(root).await {
        Err(crate::server::index_map::IndexError::StoreReplaced(_)) => {
            state.recall_target(root).await
        }
        other => other,
    };
    let (reader, flusher, appended) = match target {
        Ok(target) => target,
        // DRM-51: the message names the store and what to do.
        Err(e @ crate::server::index_map::IndexError::StoreReplaced(_)) => {
            return error_500(&e.to_string())
        }
        Err(e) => return error_500(&format!("index open failed: {e}")),
    };
    // BZR-1437: commit the appends acked before this request, if the index has
    // not, so the search sees them. Bounded; past the wait it searches the
    // last commit.
    flusher.commit_pending(appended).await;

    // Same recall body as the in-process MCP store (BZR-173) when `exclude` is
    // absent; only the reader differs. The body is already serialized JSON,
    // so the `application/json` Content-Type is set by hand.
    let exclusion = RecallExclusion {
        ids: params.exclude.clone(),
        cluster_prefixes: Vec::new(),
    };
    let agent_root = crate::layout::AgentRoot::new(root.to_path_buf());
    let result = recall_to_json_excluding(
        &reader,
        &agent_root,
        &params,
        k,
        &exclusion,
        now_sec,
        min_trust,
        mode,
    );

    match result {
        Ok(json) => (
            axum::http::StatusCode::OK,
            [(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            )],
            json,
        )
            .into_response(),
        Err(e) => error_500(&format!("recall failed: {e}")),
    }
}

//! `POST /api/v1/capture` — store captured bytes as an observation (DMD-101).

use axum::extract::{Extension, Json};
use axum::http::StatusCode;
use axum::response::IntoResponse;

use crate::captures::{CaptureBody, CaptureError};
use crate::registry::ProjectEntry;

use super::super::router::{error_400, error_500};

/// The largest request body this route reads: the 32 MiB content cap plus
/// room for JSON escaping.
pub(crate) const CAPTURE_BODY_LIMIT: usize = 3 * crate::captures::MAX_CAPTURE_BYTES;

/// `POST /api/v1/capture` — redact, store the blob, append the record.
///
/// # Body
/// [`CaptureBody`]: `content`, `kind` (`tool_output`, `diff`, `transcript`
/// or `span`), optional `label`, `source_harness`.
///
/// # Responses
/// * `201` — the [`crate::captures::Observation`] record as stored
/// * `400` — unknown `kind`, empty `source_harness`
/// * `413` — `content` over 32 MiB
/// * `500` — the store could not be written
///
/// Runs [`crate::captures::capture`], the in-process code, on a blocking
/// thread. It takes the store's own lock, never the writer lock, and does
/// not go through the coordinator: nothing the coordinator owns is touched.
pub(crate) async fn post_capture(
    Extension(project): Extension<ProjectEntry>,
    Json(body): Json<CaptureBody>,
) -> axum::response::Response {
    tracing::debug!(project_root = %project.root, "POST /api/v1/capture");
    let root = crate::layout::AgentRoot::new(std::path::PathBuf::from(&project.root));
    let res = tokio::task::spawn_blocking(move || {
        crate::captures::capture(&root, body.into(), chrono::Utc::now())
    })
    .await;
    match res {
        Ok(Ok(obs)) => (StatusCode::CREATED, axum::Json(obs)).into_response(),
        Ok(Err(e @ CaptureError::TooLarge(_))) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            axum::Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
        Ok(Err(CaptureError::Io(e))) => error_500(&format!("capture failed: {e}")),
        Ok(Err(e)) => error_400(&e.to_string()),
        Err(e) => error_500(&format!("capture task failed: {e}")),
    }
}

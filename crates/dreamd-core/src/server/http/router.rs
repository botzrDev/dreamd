//! Route mounting, middleware, and HTTP error responses.

use std::time::Duration;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::TraceLayer;

use super::handlers::{
    get_health, get_preferences, get_recall, get_salience, post_capture, post_dream, post_learn,
    post_migrate, CAPTURE_BODY_LIMIT,
};
use super::state::AppState;
use crate::daemon_client::{version_mismatch_message, VERSION_HEADER};
use crate::launcher::Launcher;

/// Peer UID injected at connection-accept time by `serve_uds`.
/// Extracted by `peer_uid_middleware` to enforce daemon-owner-only access.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
pub struct PeerUid(pub u32);

/// The peer's process id, when the socket reports one (DMD-250). Recorded
/// with an event's label evidence for forensics; it never raises a label.
#[derive(Clone, Copy, Debug)]
pub struct PeerPid(pub Option<i32>);

/// Set by [`agent_root_middleware`] when the request carried the project's
/// token and it matched (DMD-131). The learn handler records it as label
/// evidence (DMD-250).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ProjectTokenChecked;

/// Build the `/api/v1` router with `X-Agent-Root` validation middleware, the
/// request-trace stack (AILAB-189), the version handshake
/// (`version_middleware`, BZR-1519), and exactly one auth layer as the
/// outermost one: `peer_uid_middleware` (WEG-72) on Unix, or
/// [`bearer_auth_middleware`] (AILAB-192) everywhere else. The two arms are
/// mutually exclusive — no target mounts both, and none mounts neither.
pub fn build_router(state: AppState) -> axum::Router {
    let router = axum::Router::new()
        .route("/api/v1/learn", axum::routing::post(post_learn))
        .route(
            "/api/v1/capture",
            axum::routing::post(post_capture)
                .layer(axum::extract::DefaultBodyLimit::max(CAPTURE_BODY_LIMIT)),
        )
        .route("/api/v1/recall", axum::routing::get(get_recall))
        .route("/api/v1/preferences", axum::routing::get(get_preferences))
        .route("/api/v1/health", axum::routing::get(get_health))
        .route("/api/v1/dream", axum::routing::post(post_dream))
        .route("/api/v1/migrate", axum::routing::post(post_migrate))
        .route(
            "/api/v1/observability/salience",
            axum::routing::get(get_salience),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            agent_root_middleware,
        ))
        // One INFO span per request (AILAB-189). In axum the last `.layer()` is
        // the outermost, so these three read bottom-up:
        //
        //   SetRequestId       mints `x-request-id` on the request
        //     PropagateRequestId   copies that header onto the response
        //       TraceLayer           opens the span; MakeSpan reads the header
        //
        // `SetRequestIdLayer` has to stay outside both of the others, not
        // between them: `PropagateRequestId::call` reads the header off the
        // *request* it is handed and stashes it for the response, and
        // `http_make_span` reads the same header. Either one placed outside the
        // generator sees a bare request and silently records nothing — no
        // compile error, just an empty `request_id` and a response with no
        // header. `PropagateRequestIdLayer` is the test seam: it is how
        // `health_response_carries_generated_request_id` can assert the UUID
        // generator ran without installing a capturing subscriber.
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(http_make_span)
                .on_response(http_on_response),
        )
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        // The version handshake (BZR-1519), inside auth and outside the trace
        // stack: a caller that fails auth learns no version, and a 426 never
        // reaches `agent_root_middleware` or a handler.
        .layer(axum::middleware::from_fn(version_middleware));

    // `peer_uid_middleware` stays the outermost layer on Unix: auth runs before
    // everything else, tracing included. The trade is that a rejected peer
    // never reaches `TraceLayer` and so gets no `http` span. Its UID-mismatch
    // arm has its own `warn!` below carrying peer/daemon UIDs; its
    // extension-missing arm logs nothing at all, which is unreachable through
    // `serve_uds` (that drops a `peer_cred()` failure with its own warn before
    // the router is ever called).
    #[cfg(unix)]
    let router = router.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        peer_uid_middleware,
    ));

    // Off Unix there is no `SO_PEERCRED`, so the loopback-TCP listener's auth is
    // the bearer token (AILAB-203) instead, and it takes the *exact* slot
    // `peer_uid_middleware` holds above — outermost, so a caller with no
    // credential never reaches `TraceLayer` (same trade: a rejected request
    // earns no `http` span, only this layer's own reason-category `warn!`), and
    // outside `SetRequestIdLayer` for the reason spelled out at the top of this
    // fn — the generator has to stay outside `PropagateRequestId` and
    // `http_make_span`, so nothing may be wedged between them.
    //
    // The two auth layers are mutually exclusive by construction: these are
    // sibling `cfg` arms over the same binding, so a Unix build mounts peer-UID
    // and no bearer, an off-Unix build mounts bearer and no peer-UID, and there
    // is no target that mounts both or neither. `state.auth_json` — not
    // `state` — is the layer's state: the middleware needs one path and nothing
    // else, and narrowing it there keeps it from reaching for a supervisor, an
    // index handle or a registry it has no business touching before auth.
    #[cfg(not(unix))]
    let router = router.layer(axum::middleware::from_fn_with_state(
        state.auth_json.clone(),
        bearer_auth_middleware,
    ));

    router.with_state(state)
}

/// Fields lifted off a request to open the per-request `http` span (AILAB-189).
///
/// Split out of [`http_make_span`] so the extraction rule is unit-testable: a
/// `Span`'s recorded fields cannot be read back off the handle, so the only
/// other way to assert them is a capturing `tracing` subscriber, which would
/// need a test-only dependency the crate does not have.
pub(crate) struct RequestTraceFields {
    pub method: axum::http::Method,
    pub path: String,
    /// `x-request-id` if present, else `"-"`. On the live stack
    /// `SetRequestIdLayer` runs *outside* `TraceLayer`, so the header is always
    /// set by the time a span is made; `"-"` only shows up for a router
    /// exercised without that layer.
    pub request_id: String,
    /// From the [`PeerUid`] extension `serve_uds` injects at connection-accept
    /// time. `None` when the extension is absent — `peer_uid_middleware` turns
    /// that into a 403 further out, so it is not a case the span has to explain.
    #[cfg(unix)]
    pub peer_uid: Option<u32>,
}

/// Extract [`RequestTraceFields`] from a request. Read-only; no allocation
/// beyond the two owned strings.
pub(crate) fn request_trace_fields<B>(req: &axum::http::Request<B>) -> RequestTraceFields {
    RequestTraceFields {
        method: req.method().clone(),
        path: req.uri().path().to_owned(),
        request_id: req
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("-")
            .to_owned(),
        #[cfg(unix)]
        peer_uid: req.extensions().get::<PeerUid>().map(|p| p.0),
    }
}

/// Open one **INFO** span per request.
///
/// `TraceLayer`'s `DefaultMakeSpan` would never emit here: it opens at DEBUG,
/// and no default filter (`observability::init_tracing`) lets DEBUG through,
/// so a stock `TraceLayer::new_for_http()` mounts a layer that is silent in
/// every default install. Hence the hand-rolled `MakeSpan`. `status_code` and
/// `latency_ms` are declared [`tracing::field::Empty`] and filled in by
/// [`http_on_response`] once the response exists.
///
/// The span and its `http request` event are INFO. By default they land in
/// `~/.agent/dreamd.log` only, because the console's default filter holds this
/// module to WARN; `DREAMD_LOG=info` brings them to the console too
/// (BZR-1470).
#[cfg(unix)]
fn http_make_span<B>(req: &axum::http::Request<B>) -> tracing::Span {
    let f = request_trace_fields(req);
    tracing::info_span!(
        "http",
        method = %f.method,
        path = %f.path,
        request_id = %f.request_id,
        peer_uid = f.peer_uid,
        status_code = tracing::field::Empty,
        latency_ms = tracing::field::Empty,
    )
}

/// Windows has no `SO_PEERCRED`, so there is no `PeerUid` extension to read and
/// the span carries no `peer_uid` field at all rather than a permanently empty
/// one. (`PeerUid` is deliberately not intra-doc-linked here — the type is
/// `#[cfg(unix)]` and the link would not resolve on the target this arm is for.)
#[cfg(not(unix))]
fn http_make_span<B>(req: &axum::http::Request<B>) -> tracing::Span {
    let f = request_trace_fields(req);
    tracing::info_span!(
        "http",
        method = %f.method,
        path = %f.path,
        request_id = %f.request_id,
        status_code = tracing::field::Empty,
        latency_ms = tracing::field::Empty,
    )
}

/// Record the outcome onto the request's own span, then emit the one INFO
/// event that carries it.
///
/// The event is not optional decoration. `observability::init_tracing` builds
/// both layers with `fmt::layer()`, whose `with_span_events` default is
/// `FmtSpan::NONE` — the subscriber writes a line for an *event*, never for a
/// span on its own. A span reaches the log only by decorating an event that
/// happens inside it, and the only other event on this path is `TraceLayer`'s
/// default `on_request`, which is DEBUG and so silent under the default
/// filters. Recording onto the span and stopping there would have
/// produced an INFO span that is correct in every field and logs nothing.
///
/// Still deliberately *not* `DefaultOnResponse::new().level(Level::INFO)`: that
/// restates `status` and `latency` as its own event fields, duplicating what
/// the span already carries under different names. Emitting *into* the span
/// keeps this to exactly one INFO line per request with every field on the
/// span, which is also why `on_request` keeps its DEBUG default rather than
/// being promoted. A 5xx additionally draws `DefaultOnFailure`'s ERROR
/// `response failed` line — that classifier is left at its default on purpose,
/// since a failed request earning a second line at a louder level is the point.
fn http_on_response<B>(
    response: &axum::http::Response<B>,
    latency: Duration,
    span: &tracing::Span,
) {
    span.record("status_code", response.status().as_u16());
    // f64 milliseconds, not `as_millis()`: that truncates, and the warm path
    // runs well under a millisecond (PERF.md), so an integer field would read
    // `latency_ms=0` on nearly every request and carry no information.
    span.record("latency_ms", latency.as_secs_f64() * 1000.0);
    tracing::info!(parent: span, "http request");
}

/// The daemon half of the version handshake (BZR-1519).
///
/// - no [`VERSION_HEADER`] on the request (curl, an older client): served;
/// - a header equal to this binary's `CARGO_PKG_VERSION`: served;
/// - any other value, empty included: **426** with
///   `{"error": version_mismatch_message(client, daemon, Launcher::Binary)}`,
///   and the handler does not run. The daemon does not know the client's
///   launcher, so this body names the `dreamd` binary. A dreamd client builds
///   its own sentence from the [`VERSION_HEADER`] on the response.
///
/// Every response this layer returns carries the daemon's version in
/// [`VERSION_HEADER`]. The versions are compared as strings.
pub async fn version_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    const DAEMON: &str = env!("CARGO_PKG_VERSION");
    let client = req
        .headers()
        .get(VERSION_HEADER)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    let mut resp = match client {
        // The daemon cannot know the client's launcher; a dreamd client builds its own sentence.
        Some(client) if client != DAEMON => (
            StatusCode::UPGRADE_REQUIRED,
            axum::Json(serde_json::json!({
                "error": version_mismatch_message(&client, DAEMON, Launcher::Binary)
            })),
        )
            .into_response(),
        _ => next.run(req).await,
    };
    resp.headers_mut()
        .insert(VERSION_HEADER, axum::http::HeaderValue::from_static(DAEMON));
    resp
}

/// 400 for a request with no `X-Agent-Root` (DRM-102).
pub(crate) const AGENT_ROOT_MISSING: &str =
    "X-Agent-Root header missing: send the absolute path of the folder that holds .agent/";
/// 400 for an `X-Agent-Root` whose bytes are not UTF-8 (DRM-102).
pub(crate) const AGENT_ROOT_NOT_UTF8: &str =
    "X-Agent-Root is not UTF-8: send the absolute path of the folder that holds .agent/";
/// 400 for an empty or relative `X-Agent-Root`; the value follows (DRM-102).
pub(crate) const AGENT_ROOT_NOT_ABSOLUTE: &str =
    "X-Agent-Root must be the absolute path of the folder that holds .agent/";

/// Validate `X-Agent-Root` and resolve the project via `registry.toml`.
///
/// The value is the project path's UTF-8 text, sent as raw bytes with no
/// percent-encoding, so a path with non-ASCII letters is accepted. It must be
/// absolute: nothing is resolved against the daemon's working directory
/// (DRM-102).
///
/// The lookup goes through [`AppState::registry`], which parses the file once
/// per file identity, and runs on `spawn_blocking`, because it stats the file
/// and resolves the path to its canonical form (BZR-1243). Inserts
/// [`ProjectEntry`](crate::registry::ProjectEntry) into request extensions on
/// success.
///
/// # Errors
/// * `400` — header missing, not UTF-8, or empty or relative; each message
///   starts `X-Agent-Root` and states the rule, and a relative value is
///   quoted after it
/// * `403` — path registered, but `X-Dreamd-Project-Token` is missing or is
///   not the token in `<root>/.agent/.dreamd/project_token` (DMD-131). The
///   daemon mints that file on the first request for a store that has none.
/// * `404` — path not registered
/// * `500` — registry read/parse failure, or the token could not be read or
///   minted
pub async fn agent_root_middleware(
    axum::extract::State(state): axum::extract::State<AppState>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let agent_root_str = match req.headers().get("x-agent-root") {
        None => return error_400(AGENT_ROOT_MISSING),
        Some(value) => match std::str::from_utf8(value.as_bytes()) {
            Err(_) => return error_400(AGENT_ROOT_NOT_UTF8),
            Ok(s) if !std::path::Path::new(s).is_absolute() => {
                return error_400(&format!("{AGENT_ROOT_NOT_ABSOLUTE}; got {s:?}"));
            }
            Ok(s) => s.to_owned(),
        },
    };

    // The presented project token (DMD-131). A value that is not visible
    // ASCII is the same as none: it cannot be a token.
    let presented: Option<String> = req
        .headers()
        .get(crate::project_token::PROJECT_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let cache = std::sync::Arc::clone(&state.registry);
    let resolved = tokio::task::spawn_blocking(move || {
        let entry = cache.resolve(std::path::Path::new(&agent_root_str))?;
        let Some(entry) = entry else {
            return Ok(ProjectGate::NotRegistered);
        };
        let root = std::path::Path::new(&entry.root);
        // A registered root with no `.agent/` holds no memory to guard and no
        // place for a token. The request goes on, and the handler answers it
        // as before (a store that is not there).
        if !crate::layout::AgentRoot::new(root).agent_dir().is_dir() {
            return Ok(ProjectGate::Admitted(entry));
        }
        // Mints into the store when it has no token yet, so the next request
        // from a caller that can read the store gets in.
        let token = match crate::project_token::load_or_mint(root) {
            Ok(token) => token,
            Err(e) => return Ok(ProjectGate::TokenUnavailable(e.to_string())),
        };
        let admitted = presented.as_deref().is_some_and(|p| token.matches_hex(p));
        Ok::<_, std::io::Error>(if admitted {
            ProjectGate::TokenAdmitted(entry)
        } else {
            ProjectGate::Refused(crate::project_token::refused_message(root))
        })
    })
    .await;

    match resolved {
        Ok(Ok(ProjectGate::Admitted(entry))) => {
            req.extensions_mut().insert(entry);
            next.run(req).await
        }
        Ok(Ok(ProjectGate::TokenAdmitted(entry))) => {
            req.extensions_mut().insert(entry);
            req.extensions_mut().insert(ProjectTokenChecked);
            next.run(req).await
        }
        Ok(Ok(ProjectGate::NotRegistered)) => error_404("agent root not registered"),
        Ok(Ok(ProjectGate::Refused(msg))) => {
            // Never the presented value, never the token.
            tracing::warn!("project token missing or wrong -- 403");
            error_403(&msg)
        }
        Ok(Ok(ProjectGate::TokenUnavailable(e))) => {
            error_500(&format!("project token unavailable: {e}"))
        }
        // A panicked or canceled lookup is the same failure as a bad read.
        Ok(Err(_)) | Err(_) => error_500("registry read failed"),
    }
}

/// What [`agent_root_middleware`] decided for a request's project.
enum ProjectGate {
    /// Registered, with no `.agent/` to guard, so no token was checked.
    Admitted(crate::registry::ProjectEntry),
    /// Registered, and the request carried the project's token.
    TokenAdmitted(crate::registry::ProjectEntry),
    /// The root is not in the registry: `404`.
    NotRegistered,
    /// Registered, but the token is missing or wrong: `403` with this text.
    Refused(String),
    /// The token could not be read or minted: `500`.
    TokenUnavailable(String),
}

/// Enforce daemon-owner-only access via peer UID from `SO_PEERCRED`.
///
/// The UDS accept loop injects [`PeerUid`] before the HTTP stack runs.
/// Compares against [`AppState::daemon_uid`] set at `run_watch` startup.
///
/// # Errors
/// * `403` — UID mismatch or extension missing
#[cfg(unix)]
pub async fn peer_uid_middleware(
    axum::extract::State(state): axum::extract::State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let peer_uid = req.extensions().get::<PeerUid>().map(|p| p.0);

    match peer_uid {
        Some(uid) if uid == state.daemon_uid => next.run(req).await,
        Some(uid) => {
            tracing::warn!(
                peer_uid = uid,
                daemon_uid = state.daemon_uid,
                "UID mismatch -- 403"
            );
            error_403("forbidden: peer UID does not match daemon owner")
        }
        None => error_403("forbidden: peer UID not available"),
    }
}

/// The one body every bearer rejection returns, whatever went wrong.
///
/// Deliberately uninformative. A client must not be able to tell "no
/// `auth.json` yet" from "the file is the wrong shape" from "your token is
/// wrong" — three distinguishable answers turn the endpoint into a probe
/// oracle that reports on the daemon's install state, and the last one
/// confirms a guessed length or alphabet. The operator-facing detail lives in
/// [`crate::daemon_client::AuthTokenError`]'s `Display`, which reaches the
/// daemon's own log and `dreamd watch`'s start failure, never a response body.
const BEARER_UNAUTHORIZED: &str = "unauthorized: a valid `Authorization: Bearer <token>` header is required (see `dreamd service install`)";

/// Split `Bearer <credential>` and return the credential, or `None` if the
/// header value is not that shape.
///
/// The scheme is matched ASCII-case-insensitively (RFC 7235 makes it so, and
/// HTTP clients differ on the casing they send), followed by **exactly one**
/// space and a non-empty credential. `split_once` consumes exactly one space,
/// so a credential that still begins with one came from `Bearer  <token>` and
/// is rejected rather than silently carrying whitespace into
/// [`crate::daemon_client::AuthToken::matches_hex`].
fn bearer_credential(raw: &str) -> Option<&str> {
    let (scheme, credential) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    if credential.is_empty() || credential.starts_with(' ') {
        return None;
    }
    Some(credential)
}

/// Enforce the bearer token from `~/.agent/auth.json` (AILAB-192, AILAB-203).
///
/// Mounted by [`build_router`] on the non-Unix target **only**, as the
/// outermost layer, in the same slot Unix gives `peer_uid_middleware` and for
/// the same reason: auth runs before `TraceLayer`, and outside
/// `SetRequestIdLayer`'s generator so nothing is wedged between it and
/// `PropagateRequestId`. The function itself is `cfg`-free so that Linux
/// compiles and tests it — a `#[cfg(not(unix))]` body would be invisible to
/// every check that guards main.
///
/// [`crate::daemon_client::read_auth_token`] runs on **every** request. There
/// is no cache, no `OnceCell` and no memoized `AuthToken` anywhere on this
/// path, and that absence is the whole proof that a
/// `dreamd service install --force` which rotates `auth.json` mid-session
/// invalidates the old credential on the very next request — the alternative
/// is a daemon that keeps honoring a token the operator has already revoked
/// until it is restarted. The cost is a synchronous read of a few dozen bytes
/// from the daemon's own home inside an `async fn`.
///
/// # Errors
/// * `401` — `Authorization` missing, not visible ASCII, or not
///   `Bearer <non-empty credential>`; `auth_json` is `None` (fail closed —
///   never serve unauthenticated); `auth.json` absent, unreadable, or not
///   `{"token":"<64 hex>"}`; or the presented credential does not match.
///
/// **401, never 403.** Every branch above returns the same status and the same
/// `BEARER_UNAUTHORIZED` body. `403` is the peer-UID verdict on Unix and the
/// project-token verdict of `agent_root_middleware` (DMD-131), and this layer
/// concludes neither.
///
/// The `warn!` on each rejection carries a *reason category* and nothing else
/// — never the presented credential, never the file's contents, never the
/// token. An [`AuthToken`](crate::daemon_client::AuthToken) is not `{:?}`-ed
/// into a log either, redacting `Debug` or no: the rule is that the secret has
/// no path to a log line at all, not that one particular formatter is
/// currently safe.
pub async fn bearer_auth_middleware(
    axum::extract::State(auth_json): axum::extract::State<Option<std::path::PathBuf>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let header = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .map(|value| value.to_str());

    // Owned, exactly as `agent_root_middleware` owns its `X-Agent-Root`: the
    // borrow would otherwise be alive across `next.run(req)`, which consumes
    // the request the header was read from. 64 bytes per authenticated request.
    let credential = match header {
        None => {
            tracing::warn!(
                reason = "missing_authorization",
                "bearer auth rejected -- 401"
            );
            return error_401(BEARER_UNAUTHORIZED);
        }
        // `to_str` refuses anything outside visible ASCII, which is every
        // non-UTF-8 byte sequence and every multi-byte character alike. A
        // credential is 64 hex digits, so there is nothing legitimate to lose.
        Some(Err(_)) => {
            tracing::warn!(
                reason = "malformed_authorization",
                "bearer auth rejected -- 401"
            );
            return error_401(BEARER_UNAUTHORIZED);
        }
        Some(Ok(raw)) => match bearer_credential(raw) {
            Some(credential) => credential.to_owned(),
            None => {
                tracing::warn!(
                    reason = "malformed_authorization",
                    "bearer auth rejected -- 401"
                );
                return error_401(BEARER_UNAUTHORIZED);
            }
        },
    };

    // Fail closed. A router built without a token path has no way to
    // authenticate anyone, so it authenticates no one — the alternative
    // reading, "no path configured means no auth required", would turn a
    // missing `with_auth_json` call into an unauthenticated daemon on a port
    // every local process can dial.
    let Some(auth_json) = auth_json else {
        tracing::warn!(reason = "no_auth_file", "bearer auth rejected -- 401");
        return error_401(BEARER_UNAUTHORIZED);
    };

    let token = match crate::daemon_client::read_auth_token(&auth_json) {
        Ok(token) => token,
        Err(e) => {
            // Three variants, two categories, one status. `Malformed` shares
            // `unreadable_auth_file` rather than earning a third name: the
            // reason vocabulary is closed on purpose, and "the file is there
            // but yielded no token" is one operator problem
            // (`dreamd service install --force`) whether the bytes were
            // unreadable or the wrong shape. The error's own message is not
            // logged — `Unreadable` carries an OS string and `Missing` a path,
            // and the category is all this layer is allowed to say.
            let reason = match e {
                crate::daemon_client::AuthTokenError::Missing(_) => "no_auth_file",
                crate::daemon_client::AuthTokenError::Unreadable(_)
                | crate::daemon_client::AuthTokenError::Malformed(_) => "unreadable_auth_file",
            };
            tracing::warn!(reason, "bearer auth rejected -- 401");
            return error_401(BEARER_UNAUTHORIZED);
        }
    };

    // Constant-time XOR fold inside `matches_hex`; see its doc comment for why
    // it must not be "simplified" to an array `==`.
    if !token.matches_hex(&credential) {
        tracing::warn!(reason = "token_mismatch", "bearer auth rejected -- 401");
        return error_401(BEARER_UNAUTHORIZED);
    }

    next.run(req).await
}

/// `403 Forbidden` with an `{"error": msg}` body: the peer-UID verdict on
/// Unix, and the project-token verdict (DMD-131) on every target.
pub(crate) fn error_403(msg: &str) -> axum::response::Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({ "error": msg })),
    )
        .into_response()
}

/// `401 Unauthorized` with an `{"error": msg}` body: the bearer verdict
/// (AILAB-192). Not gated to `not(unix)`: `bearer_auth_middleware` is
/// `cfg`-free so Linux compiles and tests it, so its response helper has to
/// be too.
pub(crate) fn error_401(msg: &str) -> axum::response::Response {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({ "error": msg })),
    )
        .into_response()
}

/// `400 Bad Request` with an `{"error": msg}` body.
pub(crate) fn error_400(msg: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        axum::Json(serde_json::json!({ "error": msg })),
    )
        .into_response()
}

/// `404 Not Found` with an `{"error": msg}` body.
pub(crate) fn error_404(msg: &str) -> axum::response::Response {
    (
        StatusCode::NOT_FOUND,
        axum::Json(serde_json::json!({ "error": msg })),
    )
        .into_response()
}

/// `500 Internal Server Error` with an `{"error": msg}` body.
pub(crate) fn error_500(msg: &str) -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        axum::Json(serde_json::json!({ "error": msg })),
    )
        .into_response()
}

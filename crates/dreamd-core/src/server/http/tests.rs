//! HTTP ingress contract tests and shared test fixtures.
//!
//! Every Unix `AppState` built here sets `auth_json: None`: Unix auth is the
//! peer UID, so `build_router` mounts no bearer layer and never reads that
//! path (AILAB-192).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::handlers::PREFERENCES_SIZE_CAP;
use super::router::{bearer_auth_middleware, request_trace_fields};
use super::{build_router, AppState, PeerUid};
use crate::coordinator::MemoryCoordinatorMsg;
use crate::layout::AgentRoot;
use crate::registry::RegistryCache;
use crate::server::lifecycle::Supervisor;
use crate::server::ProjectResourceMap;
use crate::writer_lock::{WriterKind, WriterLock};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Utc};
use dreamd_protocol::{AgentLearning, EventId};
use tokio::sync::oneshot;
use tower::ServiceExt;

/// Set `X-Agent-Root` to `root` and, when `root` holds a store, the project's
/// token too (DMD-131), as every real client does.
pub(crate) trait AgentRootExt {
    fn agent_root(self, root: impl AsRef<str>) -> Self;
}

impl AgentRootExt for axum::http::request::Builder {
    fn agent_root(self, root: impl AsRef<str>) -> Self {
        let root = root.as_ref();
        let builder = self.header("x-agent-root", root);
        match crate::project_token::load_or_mint(std::path::Path::new(root)) {
            Ok(token) => builder.header(crate::project_token::PROJECT_TOKEN_HEADER, token.as_hex()),
            Err(_) => builder,
        }
    }
}

const SAMPLE_ULID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

fn make_test_state(registry_path: PathBuf) -> AppState {
    let (supervisor, _rx) = Supervisor::for_backpressure_test();
    AppState {
        registry: Arc::new(RegistryCache::new(registry_path.clone())),
        registry_path,
        supervisor: Arc::new(supervisor),
        runtimes: Arc::new(Mutex::new(ProjectResourceMap::with_defaults())),
        opening: Default::default(),
        daemon_uid: nix::unistd::Uid::current().as_raw(),
        primary: None,
        auth_json: None,
    }
}

/// One project writer token per root per test; every open and start on that
/// root in the test borrows it.
fn writer_lock(agent_root: &AgentRoot) -> WriterLock {
    WriterLock::acquire(agent_root, WriterKind::Watch).expect("project writer lock")
}

/// State backed by a real `MemoryCoordinator` for tests that need actual
/// append semantics (durability, dedup, 413 rejection). Booted the way
/// `run_watch` boots its project: `.agent/` exists, the project writer lock,
/// the index pinned as `primary`, and a coordinator wired to it. The lock lives
/// on in the index and coordinator tasks.
fn make_real_state(project_dir: &std::path::Path, registry_path: PathBuf) -> AppState {
    make_real_state_with_cadence(
        project_dir,
        registry_path,
        crate::server::DEFAULT_COMMIT_CADENCE,
    )
}

/// [`make_real_state`] with the primary index committing every `cadence`.
fn make_real_state_with_cadence(
    project_dir: &std::path::Path,
    registry_path: PathBuf,
    cadence: std::time::Duration,
) -> AppState {
    let canonical = std::fs::canonicalize(project_dir).expect("canonicalize project dir");
    let agent_root = AgentRoot::new(&canonical);
    std::fs::create_dir_all(agent_root.episodic_dir()).expect("episodic dir");
    let lock = writer_lock(&agent_root);
    let primary = Arc::new(
        crate::server::TantivyIndexHandle::open(&agent_root, &lock, cadence)
            .expect("open primary index for test"),
    );
    let supervisor = Supervisor::start(&agent_root, &lock, 8, Some(primary.sender()))
        .expect("start supervisor for test");
    AppState {
        registry: Arc::new(RegistryCache::new(registry_path.clone())),
        registry_path,
        supervisor: Arc::new(supervisor),
        runtimes: Arc::new(Mutex::new(ProjectResourceMap::with_defaults())),
        opening: Default::default(),
        daemon_uid: nix::unistd::Uid::current().as_raw(),
        primary: Some((canonical, primary)),
        auth_json: None,
    }
}

/// Create a TempDir + minimal AppState + Router.
/// Use for tests that only need HTTP routing without a registered project.
fn test_router() -> (tempfile::TempDir, axum::Router) {
    let dir = tempfile::tempdir().unwrap();
    let state = make_test_state(dir.path().join("registry.toml"));
    let router = build_router(state);
    (dir, router)
}

/// Inject the current process UID as PeerUid extension.
/// Required because build_router includes peer_uid_middleware, which
/// expects PeerUid to be set (as serve_uds does at connection-accept time).
#[cfg(unix)]
fn with_peer_uid(mut req: axum::http::Request<Body>) -> axum::http::Request<Body> {
    let uid = nix::unistd::Uid::current().as_raw();
    req.extensions_mut().insert(PeerUid(uid));
    req
}

fn write_registry(registry_path: &std::path::Path, root: &str) {
    // Stored roots must be canonicalized to match `RegistryCache::resolve`,
    // which canonicalizes the query path. On macOS a tempdir lives
    // under /var → /private/var (a symlink), so a raw tempdir path stored here
    // never matches the canonicalized query and every request 404s. This is
    // identity on Linux (tempdirs aren't symlinked), so it only changes macOS.
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| std::path::PathBuf::from(root));
    let root = canonical.to_string_lossy();
    std::fs::write(registry_path, format!("[[projects]]\nroot = \"{root}\"\n")).unwrap();
}

/// Create a TempDir, write a registry pointing at it, and return a mock-state
/// router + owned root path string. Keep the returned TempDir alive for the
/// duration of the test.
fn mock_router_with_dir() -> (tempfile::TempDir, String, axum::Router) {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_string_lossy().into_owned();
    write_registry(&registry_path, &root_str);
    let state = make_test_state(registry_path);
    let router = build_router(state);
    (dir, root_str, router)
}

/// Like `mock_router_with_dir` but backed by a real `MemoryCoordinator`.
/// Use for tests that need actual append/dedup/durability semantics.
/// Returns `(dir, root_str, router)`; keep `dir` alive for the test.
fn real_router_with_dir() -> (tempfile::TempDir, String, axum::Router) {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap().to_owned();
    write_registry(&registry_path, &root_str);
    let state = make_real_state(dir.path(), registry_path);
    let router = build_router(state);
    (dir, root_str, router)
}

fn sample_body(skill_action: &str, content: &str) -> serde_json::Value {
    serde_json::json!({
        "schema_version": "1.0.0",
        "id": format!("evt_{SAMPLE_ULID}"),
        "timestamp": "2026-05-20T12:00:00Z",
        "pain": 5.0,
        "importance": 5.0,
        "skill_action": skill_action,
        "source_harness": "test-harness",
        "content": content
    })
}

fn placeholder_learning(skill_action: &str) -> AgentLearning {
    AgentLearning {
        x_source: None,
        schema_version: "1.0.0".to_owned(),
        id: EventId::parse(&format!("evt_{SAMPLE_ULID}")).unwrap(),
        timestamp: DateTime::parse_from_rfc3339("2026-05-20T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc),
        pain: 5.0,
        importance: 5.0,
        pinned: false,
        skill_action: skill_action.to_owned(),
        source_harness: "test-harness".to_owned(),
        content: "test content".to_owned(),
    }
}

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

// ── Middleware ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn missing_x_agent_root_returns_400() {
    let (_dir, router) = test_router();

    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// BZR-1519: the version handshake, through the real layer stack. A
/// different version is 426 naming both versions and the `dreamd watch` fix,
/// before `agent_root_middleware` runs. The same version and no header at all
/// are served: here they reach today's missing-`X-Agent-Root` 400. Every
/// response the version layer returns carries the daemon's version, and auth
/// still runs first.
#[tokio::test]
async fn version_mismatch_header_returns_426_naming_both_versions() {
    const DAEMON: &str = env!("CARGO_PKG_VERSION");
    let (_dir, router) = test_router();
    let request = |version: Option<&str>| {
        let mut builder = Request::builder().method("GET").uri("/api/v1/health");
        if let Some(v) = version {
            builder = builder.header(crate::daemon_client::VERSION_HEADER, v);
        }
        builder.body(Body::empty()).unwrap()
    };
    let daemon_header = |resp: &axum::response::Response| {
        resp.headers()
            .get(crate::daemon_client::VERSION_HEADER)
            .map(|v| v.to_str().unwrap().to_owned())
    };

    for client in ["0.0.0", ""] {
        let resp = router
            .clone()
            .into_service()
            .oneshot(with_peer_uid(request(Some(client))))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UPGRADE_REQUIRED, "{client:?}");
        assert_ne!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(daemon_header(&resp).as_deref(), Some(DAEMON), "{client:?}");
        let body = body_json(resp).await;
        let error = body["error"].as_str().expect("error string");
        assert_eq!(
            error,
            crate::daemon_client::version_mismatch_message(
                client,
                DAEMON,
                crate::launcher::Launcher::Binary
            )
        );
        // DRM-122: 0.0.0 is older than the daemon, so the sentence says to
        // update the client, not to restart the daemon.
        if client == "0.0.0" {
            assert_eq!(
                error,
                format!(
                    "version mismatch: client 0.0.0, daemon {DAEMON}. This client is older \
                     than the daemon. Install dreamd {DAEMON} and restart your MCP harness, \
                     or point DREAMD_SOCK at a daemon of version 0.0.0."
                )
            );
        }
    }

    for client in [Some(DAEMON), None] {
        let resp = router
            .clone()
            .into_service()
            .oneshot(with_peer_uid(request(client)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{client:?}");
        assert_eq!(daemon_header(&resp).as_deref(), Some(DAEMON), "{client:?}");
    }

    // Auth is still the outermost layer: no peer UID is 403, not 426.
    let resp = router
        .into_service()
        .oneshot(request(Some("0.0.0")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn unregistered_agent_root_returns_404() {
    let (_dir, router) = test_router();

    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(_dir.path().to_str().unwrap())
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn registered_agent_root_passes_middleware() {
    let (_dir, root_str, router) = mock_router_with_dir();

    // Empty body without content-type: middleware passes (registered root),
    // and the Json extractor rejects with 415.
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(&root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

// DRM-102: the three `agent_root_middleware` 400 texts, written out so the
// tests pin the wording, not the constants.
const MISSING_AGENT_ROOT_TEXT: &str =
    "X-Agent-Root header missing: send the absolute path of the folder that holds .agent/";
const NOT_UTF8_AGENT_ROOT_TEXT: &str =
    "X-Agent-Root is not UTF-8: send the absolute path of the folder that holds .agent/";
const NOT_ABSOLUTE_AGENT_ROOT_TEXT: &str =
    "X-Agent-Root must be the absolute path of the folder that holds .agent/";

/// An empty-body learn POST with `agent_root` as the raw header bytes, or no
/// header.
fn learn_with_agent_root(agent_root: Option<&[u8]>) -> Request<Body> {
    let mut builder = Request::builder().method("POST").uri("/api/v1/learn");
    if let Some(bytes) = agent_root {
        builder = builder.header(
            "x-agent-root",
            axum::http::HeaderValue::from_bytes(bytes).expect("a valid header value"),
        );
    }
    with_peer_uid(builder.body(Body::empty()).unwrap())
}

/// DRM-102 test 1 (LP-HTTP-03): a relative or empty `X-Agent-Root` is 400,
/// naming the rule and the value. Nothing is resolved against the daemon's
/// working directory.
#[tokio::test]
async fn relative_or_empty_agent_root_is_400_naming_the_rule() {
    let (_dir, _root_str, router) = mock_router_with_dir();
    for v in [".", "../q", "", "relative/p"] {
        let resp = router
            .clone()
            .into_service()
            .oneshot(learn_with_agent_root(Some(v.as_bytes())))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{v:?}");
        assert_eq!(
            body_json(resp).await["error"],
            format!("{NOT_ABSOLUTE_AGENT_ROOT_TEXT}; got {v:?}").as_str(),
            "{v:?}"
        );
    }
}

/// DRM-102 test 2 (LP-MCP-02): a registered root with a non-ASCII letter,
/// sent as its UTF-8 bytes, passes the middleware: an empty learn body is
/// 415.
#[tokio::test]
async fn non_ascii_agent_root_passes_the_middleware() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("été").join("p");
    std::fs::create_dir_all(&root).unwrap();
    let root_str = root.to_str().expect("a UTF-8 tempdir").to_owned();
    let registry_path = dir.path().join("registry.toml");
    write_registry(&registry_path, &root_str);
    let router = build_router(make_test_state(registry_path));

    let resp = router
        .into_service()
        .oneshot(learn_with_agent_root(Some(root_str.as_bytes())))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

/// DRM-102 test 3: a missing header and one whose bytes are not UTF-8 are
/// 400, each naming its rule.
#[tokio::test]
async fn missing_or_non_utf8_agent_root_names_the_rule() {
    let (_dir, _root_str, router) = mock_router_with_dir();
    let cases: [(Option<&[u8]>, &str); 2] = [
        (None, MISSING_AGENT_ROOT_TEXT),
        (Some(&b"/tmp/\xff"[..]), NOT_UTF8_AGENT_ROOT_TEXT),
    ];
    for (agent_root, want) in cases {
        let resp = router
            .clone()
            .into_service()
            .oneshot(learn_with_agent_root(agent_root))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{want}");
        assert_eq!(body_json(resp).await["error"], want);
    }
}

/// DRM-102 test 4: every middleware 400 starts with the prefix the MCP
/// client maps to `-32600`, and each constant is the text tests 1 and 3 pin.
#[test]
fn agent_root_messages_share_the_client_prefix() {
    use super::router::{AGENT_ROOT_MISSING, AGENT_ROOT_NOT_ABSOLUTE, AGENT_ROOT_NOT_UTF8};
    for (constant, text) in [
        (AGENT_ROOT_MISSING, MISSING_AGENT_ROOT_TEXT),
        (AGENT_ROOT_NOT_UTF8, NOT_UTF8_AGENT_ROOT_TEXT),
        (AGENT_ROOT_NOT_ABSOLUTE, NOT_ABSOLUTE_AGENT_ROOT_TEXT),
    ] {
        assert!(
            constant.starts_with(crate::daemon_client::AGENT_ROOT_REJECTED_PREFIX),
            "{constant}"
        );
        assert_eq!(constant, text);
    }
}

#[tokio::test]
async fn learn_without_content_type_returns_415() {
    // `post_learn` is wired, so an empty body without a content type fails
    // the Json extractor with 415.
    let (_dir, root_str, router) = mock_router_with_dir();

    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(&root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

// ── POST /api/v1/learn (WEG-68) ──────────────────────────────────────────────

#[tokio::test]
async fn learn_valid_body_returns_201() {
    let (dir, root_str, router) = real_router_with_dir();
    let agent_root = AgentRoot::new(dir.path());

    let body = sample_body("rust::cargo::test", "learned something useful");
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(&root_str)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let json = body_json(resp).await;
    assert!(
        json["id"].as_str().unwrap().starts_with("evt_"),
        "id must be daemon-minted"
    );
    let resp_ts = json["timestamp"].as_str().unwrap();
    assert_ne!(
        resp_ts, "2026-05-20T12:00:00+00:00",
        "response timestamp must not echo the client-supplied value"
    );
    assert_eq!(json["deduplicated"], false);

    let jsonl = std::fs::read_to_string(agent_root.episodic_jsonl()).unwrap();
    let record: AgentLearning = serde_json::from_str(jsonl.lines().next().unwrap()).unwrap();
    assert_eq!(
        record.timestamp.to_rfc3339(),
        resp_ts,
        "on-disk timestamp must match the learn response"
    );
}

/// DMD-250: the daemon records the label evidence it observed: its own
/// channel and the project token. A body that claims a label, a high cap or
/// an unknown name never raises it, and is never refused.
#[tokio::test]
async fn learn_records_label_evidence_and_never_refuses_on_a_label() {
    use crate::labels::{Channel, ContentOrigin, ProjectTokenEvidence};
    let (dir, root_str, router) = real_router_with_dir();
    let agent_root = AgentRoot::new(dir.path());
    let mut service = router.into_service();

    let mut ids = Vec::new();
    for (cap, origin, extra) in [
        (
            None,
            None,
            serde_json::json!({"x_trust": "daemon", "label": "daemon"}),
        ),
        (Some("daemon"), Some("user"), serde_json::json!({})),
        (Some("legacy"), Some("web"), serde_json::json!({})),
        (
            Some("no_such_label"),
            Some("no_such_origin"),
            serde_json::json!({}),
        ),
    ] {
        let mut body = sample_body("rust::cargo::test", "learned something useful");
        body["source_harness"] = "daemon".into();
        if let Some(cap) = cap {
            body["trust_cap"] = cap.into();
        }
        if let Some(origin) = origin {
            body["content_origin"] = origin.into();
        }
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        let req = with_peer_uid(
            Request::builder()
                .method("POST")
                .uri("/api/v1/learn")
                .agent_root(&root_str)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        );
        let resp = (&mut service).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        ids.push(body_json(resp).await["id"].as_str().unwrap().to_owned());
    }

    let lines = crate::labels::read_label_lines(&agent_root.provenance_labels()).unwrap();
    let got: Vec<(&str, &str)> = lines
        .iter()
        .map(|l| (l.event_id.as_str(), l.label.as_str()))
        .collect();
    assert_eq!(
        got,
        vec![
            (ids[0].as_str(), "local_unverified"),
            (ids[1].as_str(), "local_unverified"),
            (ids[2].as_str(), "legacy"),
            (ids[3].as_str(), "unknown"),
        ]
    );
    for line in &lines {
        assert_eq!(line.channel, Channel::daemon_api());
        assert_eq!(line.project_token, ProjectTokenEvidence::Ok);
        assert_eq!(line.claimed_harness, "daemon");
    }
    assert_eq!(lines[1].content_origin, Some(ContentOrigin::User));
    assert_eq!(lines[3].content_origin, Some(ContentOrigin::Unknown));
    assert_eq!(lines[3].trust_cap.as_deref(), Some("unknown"));
}

/// DMD-253: the body the daemon-mode MCP client sends, signed by a
/// registered client, reads `registered_client`; the same body replayed, or
/// edited after signing, reads `local_unverified`. Nothing is refused.
#[tokio::test]
async fn learn_checks_a_registered_client_mac() {
    use crate::clients::{self, ClientCheck, ClientSigner};
    use crate::memory_store::{build_learn_request, AppendRequest};
    use http_body_util::BodyExt as _;
    let (dir, root_str, router) = real_router_with_dir();
    let agent_root = AgentRoot::new(dir.path());
    std::fs::create_dir_all(agent_root.agent_dir()).unwrap();
    clients::register(&agent_root, "claude-code", 0).unwrap();
    let signer = ClientSigner::new(agent_root.clone(), "claude-code");
    let mut service = router.into_service();

    let mut req = AppendRequest {
        x_source: None,
        content: "learned something useful".into(),
        source_harness: "claude-code".into(),
        skill_action: "rust::cargo::test".into(),
        pain: Some(4.0),
        importance: None,
        client_dedup_key: None,
        pinned: false,
        trust_cap: None,
        content_origin: Some("user".into()),
        client_auth: None,
    };
    req.client_auth = signer.sign(&req.body_sha256());
    let wire = build_learn_request(&req, &root_str).unwrap();
    let body = wire.into_body().collect().await.unwrap().to_bytes();
    let mut edited: serde_json::Value = serde_json::from_slice(&body).unwrap();
    edited["content"] = "something else".into();
    let edited = serde_json::to_vec(&edited).unwrap();

    for bytes in [body.to_vec(), body.to_vec(), edited] {
        let post = with_peer_uid(
            Request::builder()
                .method("POST")
                .uri("/api/v1/learn")
                .agent_root(&root_str)
                .header("content-type", "application/json")
                .body(Body::from(bytes))
                .unwrap(),
        );
        let resp = (&mut service).oneshot(post).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    let lines = crate::labels::read_label_lines(&agent_root.provenance_labels()).unwrap();
    let got: Vec<(&str, Option<ClientCheck>)> = lines
        .iter()
        .map(|l| (l.label.as_str(), l.client_check))
        .collect();
    assert_eq!(
        got,
        vec![
            ("registered_client", Some(ClientCheck::Ok)),
            ("local_unverified", Some(ClientCheck::Replayed)),
            ("local_unverified", Some(ClientCheck::Invalid)),
        ]
    );
    assert_eq!(lines[0].client_name.as_deref(), Some("claude-code"));
    assert_eq!(lines[0].harness_mismatch, Some(false));
}

/// DMD-254: recall hits carry `observers`, `depth` and `relayed`. The
/// observer is the client whose MAC checked, else `local`, never the claimed
/// harness; `client=` sets `relayed` for an active registered client only.
#[tokio::test]
async fn recall_reports_observers_depth_and_relayed() {
    use crate::clients::{self, ClientSigner};
    use crate::memory_store::{build_learn_request, AppendRequest};
    use http_body_util::BodyExt as _;
    let (dir, root_str, router) = real_router_with_dir();
    let agent_root = AgentRoot::new(dir.path());
    std::fs::create_dir_all(agent_root.agent_dir()).unwrap();
    let claude = clients::register(&agent_root, "claude-code", 0).unwrap();
    clients::register(&agent_root, "cursor", 0).unwrap();
    let signer = ClientSigner::new(agent_root.clone(), "claude-code");

    let append = |content: &str| AppendRequest {
        x_source: None,
        content: content.into(),
        source_harness: "cursor".into(),
        skill_action: "rust::cargo::test".into(),
        pain: Some(4.0),
        importance: None,
        client_dedup_key: None,
        pinned: false,
        trust_cap: None,
        content_origin: None,
        client_auth: None,
    };
    let mut signed = append("zephyrquill signed by claude");
    signed.client_auth = signer.sign(&signed.body_sha256());
    let unsigned = append("zephyrquill sent unsigned");
    let mut ids = Vec::new();
    for req in [signed, unsigned] {
        let wire = build_learn_request(&req, &root_str).unwrap();
        let body = wire.into_body().collect().await.unwrap().to_bytes();
        let post = with_peer_uid(
            Request::builder()
                .method("POST")
                .uri("/api/v1/learn")
                .agent_root(&root_str)
                .header("content-type", "application/json")
                .body(Body::from(body.to_vec()))
                .unwrap(),
        );
        let resp = router.clone().into_service().oneshot(post).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        ids.push(body_json(resp).await["id"].as_str().unwrap().to_owned());
    }

    // hit id -> (observers, depth, relayed)
    let facts = |json: &serde_json::Value| -> std::collections::BTreeMap<String, (serde_json::Value, u64, bool)> {
        json["results"]
            .as_array()
            .expect("results")
            .iter()
            .map(|hit| {
                let t = &hit["trust"];
                (
                    hit["id"].as_str().unwrap().to_owned(),
                    (
                        t["observers"].clone(),
                        t["depth"].as_u64().expect("depth"),
                        t["relayed"].as_bool().expect("relayed"),
                    ),
                )
            })
            .collect()
    };

    let (status, json) = recall_of(&router, &root_str, "zephyrquill").await;
    assert_eq!(status, StatusCode::OK);
    let got = facts(&json);
    assert_eq!(got.len(), 2, "{json}");
    assert_eq!(
        got[&ids[0]],
        (serde_json::json!([claude.client_id]), 0, false),
        "no caller: never relayed; the claimed harness is not the observer: {json}"
    );
    assert_eq!(
        got[&ids[1]],
        (serde_json::json!(["local"]), 0, false),
        "{json}"
    );

    for (client, own, other) in [
        ("claude-code", false, true),
        (claude.client_id.as_str(), false, true),
        ("cursor", true, true),
        ("nobody", false, false),
    ] {
        let (status, json) =
            recall_of(&router, &root_str, &format!("zephyrquill&client={client}")).await;
        assert_eq!(status, StatusCode::OK);
        let got = facts(&json);
        assert_eq!(got[&ids[0]].2, own, "client={client}: {json}");
        assert_eq!(got[&ids[1]].2, other, "client={client}: {json}");
    }
}

#[tokio::test]
async fn learn_invalid_skill_action_returns_400() {
    let (_dir, root_str, router) = mock_router_with_dir();

    // `!` is outside [a-z0-9_]
    let body = sample_body("rust!invalid", "body");
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(root_str)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn learn_skill_action_normalised() {
    // Uppercase letters and leading/trailing whitespace must be normalized
    // before validation. "  Rust::Cargo::TEST  " → "rust::cargo::test".
    let (dir, root_str, router) = real_router_with_dir();
    let agent_root = AgentRoot::new(dir.path());

    let body = sample_body("  Rust::Cargo::TEST  ", "normalization test");
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(&root_str)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CREATED,
        "normalized form is valid"
    );

    // Verify the normalized skill_action landed on disk.
    let jsonl = std::fs::read_to_string(agent_root.episodic_jsonl()).unwrap();
    let record: serde_json::Value = serde_json::from_str(jsonl.lines().next().unwrap()).unwrap();
    assert_eq!(
        record["skill_action"].as_str().unwrap(),
        "rust::cargo::test"
    );
}

#[tokio::test]
async fn learn_missing_x_agent_root_returns_400() {
    let dir = tempfile::tempdir().unwrap();
    let state = make_test_state(dir.path().join("registry.toml"));
    let router = build_router(state);

    let body = sample_body("rust.test", "body");
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            // deliberately omitting x-agent-root
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn learn_dedup_key_returns_same_id() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    let state = make_real_state(dir.path(), registry_path);
    let router = build_router(state);

    let body = sample_body("rust::test", "dedup content");
    let body_bytes = serde_json::to_vec(&body).unwrap();

    let req1 = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(root_str)
            .header("content-type", "application/json")
            .header("x-client-dedup-key", "idempotency-key-42")
            .body(Body::from(body_bytes.clone()))
            .unwrap(),
    );
    let req2 = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(root_str)
            .header("content-type", "application/json")
            .header("x-client-dedup-key", "idempotency-key-42")
            .body(Body::from(body_bytes))
            .unwrap(),
    );

    let resp1 = router.clone().into_service().oneshot(req1).await.unwrap();
    assert_eq!(resp1.status(), StatusCode::CREATED);
    let j1 = body_json(resp1).await;

    let resp2 = router.into_service().oneshot(req2).await.unwrap();
    assert_eq!(resp2.status(), StatusCode::CREATED);
    let j2 = body_json(resp2).await;

    assert_eq!(
        j1["id"], j2["id"],
        "same dedup key must return same EventId"
    );
    assert_eq!(
        j2["deduplicated"], true,
        "second response must be flagged deduplicated"
    );
}

#[tokio::test]
async fn learn_content_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    let state = make_real_state(dir.path(), registry_path);
    let agent_root = AgentRoot::new(dir.path());
    let router = build_router(state);

    let secret = "AKIAIOSFODNN7EXAMPLE";
    let body = sample_body("rust::test", &format!("key is {secret}"));
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(root_str)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let jsonl = std::fs::read_to_string(agent_root.episodic_jsonl()).unwrap();
    let record: serde_json::Value = serde_json::from_str(jsonl.lines().next().unwrap()).unwrap();
    assert!(
        !record["content"].as_str().unwrap().contains(secret),
        "secret must not appear on disk after redaction"
    );
    assert!(
        record["content"].as_str().unwrap().contains("[REDACTED]"),
        "REDACTED marker must be present"
    );
}

#[tokio::test]
async fn learn_channel_full_returns_503() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    // Capacity-1 channel; pre-fill so the handler's try_send times out.
    let (supervisor, _drain_rx) = Supervisor::for_backpressure_test();
    let (fill_tx, _fill_rx) = oneshot::channel();
    supervisor
        .sender()
        .try_send(MemoryCoordinatorMsg::AppendLearning {
            evidence: crate::labels::AppendEvidence::in_process(),
            learning: placeholder_learning("rust.fill"),
            client_dedup_key: None,
            response_tx: fill_tx,
        })
        .expect("pre-fill on empty channel");

    let state = AppState {
        registry: Arc::new(RegistryCache::new(registry_path.clone())),
        registry_path,
        supervisor: Arc::new(supervisor),
        runtimes: Arc::new(Mutex::new(ProjectResourceMap::with_defaults())),
        opening: Default::default(),
        daemon_uid: nix::unistd::Uid::current().as_raw(),
        primary: None,
        auth_json: None,
    };
    let router = build_router(state);

    let body = sample_body("rust::test", "will not land");
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(root_str)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        resp.headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("1"),
        "503 must carry Retry-After: 1"
    );
}

#[tokio::test]
async fn learn_oversized_content_returns_413() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    let state = make_real_state(dir.path(), registry_path);
    let router = build_router(state);

    // 5 KiB content guarantees the serialized line exceeds MAX_LEARNING_LINE_BYTES.
    let body = sample_body("rust::test", &"x".repeat(5 * 1024));
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(root_str)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

// ── Learn validation: charset, score range, server stamps (WEG-275) ──────────

/// The charset rejects `.`, `-`, and `/`: a `skill_action` is `[a-z0-9_]`
/// segments joined by `::`.
#[tokio::test]
async fn learn_dotted_or_slashed_skill_action_returns_400() {
    let (_dir, root_str, router) = mock_router_with_dir();

    for bad in ["rust.tokio", "rust/borrow-checker"] {
        let body = sample_body(bad, "body");
        let req = with_peer_uid(
            Request::builder()
                .method("POST")
                .uri("/api/v1/learn")
                .agent_root(&root_str)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        );
        let resp = router.clone().into_service().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "{bad:?} must be rejected by the tightened charset"
        );
    }
}

/// `pain` / `importance` outside `0.0..=10.0` are rejected (not clamped).
#[tokio::test]
async fn learn_score_out_of_range_returns_400() {
    let (_dir, root_str, router) = mock_router_with_dir();

    for (pain, importance) in [(-3.0, 5.0), (1e9, 5.0), (5.0, -1.0), (5.0, 11.0)] {
        let body = serde_json::json!({
            "schema_version": "1.0.0",
            "id": format!("evt_{SAMPLE_ULID}"),
            "timestamp": "2026-05-20T12:00:00Z",
            "pain": pain,
            "importance": importance,
            "skill_action": "rust::test",
            "source_harness": "test-harness",
            "content": "out of range"
        });
        let req = with_peer_uid(
            Request::builder()
                .method("POST")
                .uri("/api/v1/learn")
                .agent_root(&root_str)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        );
        let resp = router.clone().into_service().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "pain={pain} importance={importance} must be rejected"
        );
    }
}

/// DRM-104 test 1 (LP-HTTP-13): a score just over 10 is refused as sent. It
/// is not read into `f32` first, where `10.0000001` would round to `10.0` and
/// pass. Nothing is written.
#[tokio::test]
async fn http_learn_rejects_scores_just_over_ten() {
    let (dir, root_str, router) = real_router_with_dir();
    let agent_root = AgentRoot::new(dir.path());
    let before = std::fs::read_to_string(agent_root.episodic_jsonl()).ok();

    for (pain, importance, want) in [
        (10.000_000_1, 5.0, "pain must be in 0.0..=10.0"),
        (5.0, 10.000_000_4, "importance must be in 0.0..=10.0"),
    ] {
        let mut body = sample_body("rust::test", "just over ten");
        body["pain"] = serde_json::json!(pain);
        body["importance"] = serde_json::json!(importance);
        let req = with_peer_uid(
            Request::builder()
                .method("POST")
                .uri("/api/v1/learn")
                .agent_root(&root_str)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        );
        let resp = router.clone().into_service().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "pain={pain} importance={importance}"
        );
        assert_eq!(body_json(resp).await, serde_json::json!({ "error": want }));
    }

    assert_eq!(
        std::fs::read_to_string(agent_root.episodic_jsonl()).ok(),
        before,
        "a refused learn writes nothing"
    );
}

/// One `POST /api/v1/learn` of `body` for `root`, with `X-Client-Dedup-Key`
/// set to the raw bytes `header` when given; returns the status and the JSON
/// body.
async fn post_learn_with(
    router: &axum::Router,
    root: &str,
    body: &serde_json::Value,
    header: Option<&[u8]>,
) -> (StatusCode, serde_json::Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/api/v1/learn")
        .agent_root(root)
        .header("content-type", "application/json");
    if let Some(bytes) = header {
        let value = axum::http::HeaderValue::from_bytes(bytes).expect("a valid header value");
        builder = builder.header("x-client-dedup-key", value);
    }
    let req = with_peer_uid(
        builder
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap(),
    );
    let resp = router.clone().into_service().oneshot(req).await.unwrap();
    let status = resp.status();
    (status, body_json(resp).await)
}

/// The episodic log's records for `dir`, or 0 when the file does not exist.
fn log_records(dir: &std::path::Path) -> usize {
    std::fs::read_to_string(AgentRoot::new(dir).episodic_jsonl())
        .map(|raw| raw.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

/// DRM-106 test 3: a header key is read from its bytes, so a non-ASCII key
/// (`clé-é`, UTF-8) dedups a retry.
#[tokio::test]
async fn learn_dedups_a_non_ascii_header_key() {
    let (dir, root_str, router) = real_router_with_dir();
    let body = sample_body("rust::test", "a non-ascii header key");
    let key = "clé-é".as_bytes();

    let (s1, j1) = post_learn_with(&router, &root_str, &body, Some(key)).await;
    let (s2, j2) = post_learn_with(&router, &root_str, &body, Some(key)).await;
    assert_eq!(
        (s1, s2),
        (StatusCode::CREATED, StatusCode::CREATED),
        "{j1} {j2}"
    );
    assert_eq!(j1["deduplicated"], false, "{j1}");
    assert_eq!(j2["deduplicated"], true, "the retry dedups: {j2}");
    assert_eq!(j1["id"], j2["id"], "one id");
    assert_eq!(log_records(dir.path()), 1, "one record");
}

/// DRM-106 test 4: a header key that is not UTF-8 is refused, and nothing
/// is written.
#[tokio::test]
async fn learn_refuses_a_header_key_that_is_not_utf8() {
    let (dir, root_str, router) = real_router_with_dir();
    let body = sample_body("rust::test", "a header key that is not utf-8");

    let (status, json) = post_learn_with(&router, &root_str, &body, Some(b"\xff\xfe")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(
        json,
        serde_json::json!({ "error": "X-Client-Dedup-Key is not UTF-8" })
    );
    assert_eq!(log_records(dir.path()), 0, "nothing is written");
}

/// DRM-106 test 5: the body's `client_dedup_key` is the key. A header with
/// the same key is fine; a header with another key is refused, and nothing
/// is written.
#[tokio::test]
async fn learn_reads_the_key_from_the_body() {
    let (dir, root_str, router) = real_router_with_dir();
    let mut body = sample_body("rust::test", "a body key");
    body["client_dedup_key"] = serde_json::json!("body-key");

    let (s1, j1) = post_learn_with(&router, &root_str, &body, None).await;
    let (s2, j2) = post_learn_with(&router, &root_str, &body, None).await;
    assert_eq!(
        (s1, s2),
        (StatusCode::CREATED, StatusCode::CREATED),
        "{j1} {j2}"
    );
    assert_eq!(j1["deduplicated"], false, "{j1}");
    assert_eq!(j2["deduplicated"], true, "a body key dedups: {j2}");
    assert_eq!(j1["id"], j2["id"], "one id");

    let (s3, j3) = post_learn_with(&router, &root_str, &body, Some(b"body-key")).await;
    assert_eq!(s3, StatusCode::CREATED, "body and header equal: {j3}");
    assert_eq!(
        j3["id"], j1["id"],
        "body and header equal: the same key: {j3}"
    );

    let (s4, j4) = post_learn_with(&router, &root_str, &body, Some(b"other-key")).await;
    assert_eq!(s4, StatusCode::BAD_REQUEST, "body and header differ: {j4}");
    assert_eq!(
        j4,
        serde_json::json!({
            "error": "client_dedup_key in the body and X-Client-Dedup-Key differ"
        })
    );
    assert_eq!(
        log_records(dir.path()),
        1,
        "one record; the refusal wrote nothing"
    );
}

/// The coordinator server-stamps `schema_version`: a client-supplied value
/// is overwritten with `RECORD_SCHEMA_VERSION` on the durable write, so an
/// HTTP client cannot choose the schema version its record is stored under.
#[tokio::test]
async fn learn_server_stamps_schema_version() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    let state = make_real_state(dir.path(), registry_path);
    let agent_root = AgentRoot::new(dir.path());
    let router = build_router(state);

    let body = serde_json::json!({
        "schema_version": "9.9",
        "id": format!("evt_{SAMPLE_ULID}"),
        "timestamp": "2026-05-20T12:00:00Z",
        "pain": 5.0,
        "importance": 5.0,
        "skill_action": "rust::test",
        "source_harness": "test-harness",
        "content": "stamp me"
    });
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(root_str)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let jsonl = std::fs::read_to_string(agent_root.episodic_jsonl()).unwrap();
    let record: serde_json::Value = serde_json::from_str(jsonl.lines().next().unwrap()).unwrap();
    assert_eq!(
        record["schema_version"].as_str().unwrap(),
        "1.0.0",
        "client-supplied schema_version must be server-stamped"
    );
}

/// AILAB-175: the wire body carries no `id` / `schema_version` / `timestamp`,
/// so a body omitting all three is valid and the daemon mints the id. Before
/// the `LearnRequest` DTO these were required fields and their absence
/// 400'd at the axum extractor, before the handler body ever ran.
#[tokio::test]
async fn learn_without_id_returns_201_and_mints_id() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    let state = make_real_state(dir.path(), registry_path);
    let router = build_router(state);

    let body = serde_json::json!({
        "pain": 5.0,
        "importance": 5.0,
        "skill_action": "rust::test",
        "source_harness": "test-harness",
        "content": "no id, no schema_version, no timestamp"
    });
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(root_str)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let json = body_json(resp).await;
    let id = json["id"].as_str().unwrap();
    assert!(id.starts_with("evt_"), "daemon-minted id, got {id:?}");
    EventId::parse(id).expect("minted id must parse as an EventId");
}

/// A client-sent `id` is **ignored, not rejected** (AILAB-175), even one that
/// would fail `EventId::parse` (which requires the `evt_` prefix + 26
/// Crockford chars). The wire DTO has no `id` field, and serde's default
/// ignore-unknown behavior on it is what makes this pass — see the type's
/// doc-comment for why it must stay that way.
#[tokio::test]
async fn learn_ignores_bogus_client_id() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    let state = make_real_state(dir.path(), registry_path);
    let router = build_router(state);

    let body = serde_json::json!({
        "id": "not-a-ulid",
        "pain": 5.0,
        "importance": 5.0,
        "skill_action": "rust::test",
        "source_harness": "test-harness",
        "content": "bogus client id"
    });
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(root_str)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CREATED,
        "a malformed client id must be ignored, not rejected"
    );

    let json = body_json(resp).await;
    let id = json["id"].as_str().unwrap();
    assert_ne!(id, "not-a-ulid", "client id must not be echoed");
    EventId::parse(id).expect("minted id must parse as an EventId");
}

/// Regression guard (AILAB-175): `build_agent_learning` hardcodes
/// `pinned: false` (MCP has no such param), so routing HTTP through it would
/// silently drop a client's `"pinned": true`. The handler re-applies it; this
/// test fails if that line is ever removed.
#[tokio::test]
async fn learn_client_pinned_true_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    let state = make_real_state(dir.path(), registry_path);
    let agent_root = AgentRoot::new(dir.path());
    let router = build_router(state);

    let body = serde_json::json!({
        "pain": 5.0,
        "importance": 5.0,
        "pinned": true,
        "skill_action": "rust::test",
        "source_harness": "test-harness",
        "content": "pin me"
    });
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(root_str)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let jsonl = std::fs::read_to_string(agent_root.episodic_jsonl()).unwrap();
    let record: AgentLearning = serde_json::from_str(jsonl.lines().next().unwrap()).unwrap();
    assert!(
        record.pinned,
        "client-supplied pinned=true must survive the build_agent_learning mapping"
    );
}

/// The coordinator server-stamps `timestamp`: a client-supplied value is
/// overwritten at durable write and echoed in the learn response.
#[tokio::test]
async fn learn_server_stamps_timestamp() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    let state = make_real_state(dir.path(), registry_path);
    let agent_root = AgentRoot::new(dir.path());
    let router = build_router(state);

    let body = serde_json::json!({
        "schema_version": "1.0.0",
        "id": format!("evt_{SAMPLE_ULID}"),
        "timestamp": "1999-01-01T00:00:00Z",
        "pain": 5.0,
        "importance": 5.0,
        "skill_action": "rust::test",
        "source_harness": "test-harness",
        "content": "stamp me"
    });
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/learn")
            .agent_root(root_str)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let json = body_json(resp).await;
    assert_ne!(
        json["timestamp"].as_str().unwrap(),
        "1999-01-01T00:00:00+00:00",
        "client-supplied timestamp must not be echoed"
    );

    let jsonl = std::fs::read_to_string(agent_root.episodic_jsonl()).unwrap();
    let record: AgentLearning = serde_json::from_str(jsonl.lines().next().unwrap()).unwrap();
    assert_eq!(
        record.timestamp.to_rfc3339(),
        json["timestamp"].as_str().unwrap(),
        "on-disk timestamp must match the learn response"
    );
}

// ── GET /api/v1/recall (WEG-69) ──────────────────────────────────────────────

#[tokio::test]
async fn recall_missing_q_param_returns_400() {
    // Axum's Query extractor rejects a missing required field with 400.
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    let state = make_test_state(registry_path);
    let router = build_router(state);

    let req = with_peer_uid(
        Request::builder()
            .method("GET")
            .uri("/api/v1/recall")
            .agent_root(root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn health_reports_fresh_empty_store() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);
    // Health opens the project's runtime, which needs `.agent/` (BZR-1243).
    std::fs::create_dir_all(AgentRoot::new(dir.path()).episodic_dir()).unwrap();

    let state = make_test_state(registry_path);
    let router = build_router(state);

    let req = with_peer_uid(
        Request::builder()
            .method("GET")
            .uri("/api/v1/health")
            .agent_root(root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert_eq!(json["index"]["stale"], serde_json::json!(false));
    assert_eq!(json["index"]["unindexed_count"], serde_json::json!(0));
}

// ── AILAB-189: per-request trace fields ──────────────────────────────────────

/// The span's field extraction, asserted directly. `Span` does not expose its
/// recorded values, so `request_trace_fields` is the seam that makes the rule
/// testable without a capturing subscriber.
#[test]
fn request_trace_fields_reads_peer_uid_and_request_id() {
    let mut req = Request::builder()
        .method("POST")
        .uri("/api/v1/learn?ignored=1")
        .header("x-request-id", "abc")
        .body(Body::empty())
        .unwrap();
    #[cfg(unix)]
    req.extensions_mut().insert(PeerUid(42));

    let fields = request_trace_fields(&req);

    assert_eq!(fields.method, axum::http::Method::POST);
    // Path only — the query string is deliberately not in the span, so a
    // recall `q=` never lands in the log.
    assert_eq!(fields.path, "/api/v1/learn");
    assert_eq!(fields.request_id, "abc");
    #[cfg(unix)]
    assert_eq!(fields.peer_uid, Some(42));
}

/// No `x-request-id` header and no `PeerUid` extension: both degrade rather
/// than panic. `"-"` is what a router exercised without `SetRequestIdLayer`
/// would record.
#[test]
fn request_trace_fields_defaults_when_header_and_extension_absent() {
    let req = Request::builder()
        .method("GET")
        .uri("/api/v1/health")
        .body(Body::empty())
        .unwrap();

    let fields = request_trace_fields(&req);

    assert_eq!(fields.request_id, "-");
    #[cfg(unix)]
    assert_eq!(fields.peer_uid, None);
}

/// End-to-end through the real layer stack: `SetRequestIdLayer` mints a UUID on
/// a request that carries no id, and `PropagateRequestIdLayer` puts it on the
/// response. Two calls must not share an id, or the generator is not running.
///
/// Shaped after `health_reports_fresh_empty_store`: a naked `/api/v1/health`
/// with no `x-agent-root` is a 400 and would never reach the trace stack.
#[tokio::test]
async fn health_response_carries_generated_request_id() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);
    // Health opens the project's runtime, which needs `.agent/` (BZR-1243).
    std::fs::create_dir_all(AgentRoot::new(dir.path()).episodic_dir()).unwrap();

    let state = make_test_state(registry_path);
    let router = build_router(state);

    let mut ids = Vec::new();
    for _ in 0..2 {
        let req = with_peer_uid(
            Request::builder()
                .method("GET")
                .uri("/api/v1/health")
                .agent_root(root_str)
                .body(Body::empty())
                .unwrap(),
        );

        let resp = router.clone().into_service().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let id = resp
            .headers()
            .get("x-request-id")
            .expect("x-request-id on response")
            .to_str()
            .unwrap()
            .to_owned();
        // Hyphenated UUID v4: 8-4-4-4-12.
        assert_eq!(id.len(), 36, "not a hyphenated UUID: {id}");
        assert_eq!(id.matches('-').count(), 4, "not a hyphenated UUID: {id}");
        ids.push(id);
    }

    assert_ne!(ids[0], ids[1], "request ids must be generated per request");
}

#[tokio::test]
async fn recall_empty_index_returns_empty_results() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    // An initialized project: the index opens under the project writer lock,
    // which never scaffolds a missing `.agent/`.
    std::fs::create_dir_all(dir.path().join(".agent")).unwrap();
    let state = make_test_state(registry_path);
    let router = build_router(state);

    let req = with_peer_uid(
        Request::builder()
            .method("GET")
            .uri("/api/v1/recall?q=test&k=5")
            .agent_root(root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert_eq!(
        json["results"],
        serde_json::json!([]),
        "empty index must return empty results array"
    );
}

// ── GET /api/v1/observability/salience (BZR-195) ─────────────────────────────

#[tokio::test]
async fn salience_report_empty_index_writes_today_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    // An initialized project: the index opens under the project writer lock,
    // which never scaffolds a missing `.agent/`.
    std::fs::create_dir_all(dir.path().join(".agent")).unwrap();
    let state = make_test_state(registry_path);
    let router = build_router(state);

    let req = with_peer_uid(
        Request::builder()
            .method("GET")
            .uri("/api/v1/observability/salience")
            .agent_root(root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert_eq!(json["schema_version"], "observability/1.0");
    assert_eq!(json["total"], 0);
    assert_eq!(
        json["histogram"],
        serde_json::json!([0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
    );
    assert_eq!(json["drift"], serde_json::Value::Null);

    let date = json["date"].as_str().unwrap();
    let snapshot = crate::layout::AgentRoot::new(dir.path())
        .dreamd_dir()
        .join("observability")
        .join(format!("salience-{date}.json"));
    assert!(snapshot.exists(), "missing {}", snapshot.display());
}

#[tokio::test]
async fn recall_returns_200_for_registered_root() {
    // Smoke test: registered root + valid q param → 200 with results array.
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    // An initialized project: the index opens under the project writer lock,
    // which never scaffolds a missing `.agent/`.
    std::fs::create_dir_all(dir.path().join(".agent")).unwrap();
    let state = make_test_state(registry_path);
    let router = build_router(state);

    let req = with_peer_uid(
        Request::builder()
            .method("GET")
            .uri("/api/v1/recall?q=axum&k=3")
            .agent_root(root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert!(
        json["results"].is_array(),
        "response must contain a results array; got: {json:?}"
    );
}

/// `GET /api/v1/recall?{query}` against an initialized, registered project.
async fn recall_with_query(query: &str) -> axum::response::Response {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);
    std::fs::create_dir_all(dir.path().join(".agent")).unwrap();
    let router = build_router(make_test_state(registry_path));

    let req = with_peer_uid(
        Request::builder()
            .method("GET")
            .uri(format!("/api/v1/recall?{query}"))
            .agent_root(root_str)
            .body(Body::empty())
            .unwrap(),
    );
    router.into_service().oneshot(req).await.unwrap()
}

/// BZR-1301 test 19: the daemon answers 414 above the shared limit, counted
/// on the decoded `q`, with the shared message as a JSON error.
#[tokio::test]
async fn recall_refuses_a_query_over_the_shared_limit() {
    use crate::ingress::{query_too_long_message, MAX_RECALL_QUERY_BYTES};

    let resp = recall_with_query(&format!("q={}", "a".repeat(MAX_RECALL_QUERY_BYTES + 1))).await;
    assert_eq!(resp.status(), StatusCode::URI_TOO_LONG);
    assert_eq!(
        resp.headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(
        body_json(resp).await,
        serde_json::json!({ "error": query_too_long_message() })
    );

    let resp = recall_with_query(&format!("q={}", "a".repeat(MAX_RECALL_QUERY_BYTES))).await;
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "a query at the limit is searched"
    );

    // MAX_RECALL_QUERY_BYTES decoded, three times that on the wire.
    let encoded = "%C3%A9".repeat(MAX_RECALL_QUERY_BYTES / 2);
    let resp = recall_with_query(&format!("q={encoded}")).await;
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "the limit counts decoded bytes, not the encoded URI"
    );
}

/// BZR-1301 test 21 (D1) asserted that a query the parser rejected was a 400
/// with a JSON error, not a 500. DRM-108 changed the expectation: recall
/// takes any text, so both queries are a 200 with a `results` array.
#[tokio::test]
async fn recall_takes_former_parse_errors() {
    for query in ["q=rust%3A%3Atokio", "q=%22unbalanced"] {
        let resp = recall_with_query(query).await;
        assert_eq!(resp.status(), StatusCode::OK, "{query}");
        let json = body_json(resp).await;
        assert!(json["results"].is_array(), "{query}: {json}");
    }
}

/// DRM-108 test 7: a `q` with an apostrophe, parentheses and a colon gets a
/// 200 over HTTP, where the parser answered 400.
#[tokio::test]
async fn recall_takes_any_text_over_http() {
    let resp = recall_with_query("q=What%27s%20parse_config()%3A").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert!(json["results"].is_array(), "{json}");
}

/// BZR-1301 test 20: above 65,534 URI bytes hyper refuses the request
/// before routing, with an empty-bodied 414. Unchanged by this ticket; the
/// client's 414 arm relies on it.
#[cfg(unix)]
#[tokio::test]
async fn hyper_refuses_a_request_target_over_its_uri_limit() {
    use crate::server::uds_server::{bind_api_socket, serve_uds};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("uri.sock");
    let router = build_router(make_test_state(dir.path().join("registry.toml")));
    let listener = bind_api_socket(&sock_path).expect("bind");
    tokio::spawn(async move {
        serve_uds(listener, router).await.ok();
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let mut stream = tokio::net::UnixStream::connect(&sock_path)
        .await
        .expect("connect");
    let request = format!(
        "GET /api/v1/recall?q={} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        "a".repeat(70_000)
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write request");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read response");
    let response = String::from_utf8_lossy(&response);
    assert!(response.starts_with("HTTP/1.1 414"), "got: {response}");
    let (_, body) = response.split_once("\r\n\r\n").expect("head and body");
    assert!(body.is_empty(), "hyper's 414 has no body; got: {body:?}");
}

// ── WEG-72: SO_PEERCRED middleware tests ─────────────────────────────────────

#[cfg(unix)]
#[tokio::test]
async fn peer_uid_middleware_allows_matching_uid() {
    let dir = tempfile::tempdir().unwrap();
    let state = make_test_state(dir.path().join("registry.toml"));
    let router = build_router(state);

    // Inject the correct UID — middleware should pass through.
    // agent_root_middleware will reject with 400 (no X-Agent-Root), which is fine.
    let req = with_peer_uid(
        Request::builder()
            .method("GET")
            .uri("/api/v1/recall?q=test")
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    // peer_uid check passes; agent_root check fails with 400 (no header)
    assert_ne!(resp.status(), StatusCode::FORBIDDEN);
}

#[cfg(unix)]
#[tokio::test]
async fn peer_uid_middleware_rejects_wrong_uid() {
    let dir = tempfile::tempdir().unwrap();
    let state = make_test_state(dir.path().join("registry.toml"));
    let router = build_router(state);

    // Inject a UID that doesn't match daemon_uid.
    let wrong_uid = nix::unistd::Uid::current().as_raw().wrapping_add(1);
    let mut req = Request::builder()
        .method("GET")
        .uri("/api/v1/recall?q=test")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(PeerUid(wrong_uid));

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[cfg(unix)]
#[tokio::test]
async fn peer_uid_middleware_rejects_missing_peer_uid() {
    let dir = tempfile::tempdir().unwrap();
    let state = make_test_state(dir.path().join("registry.toml"));
    let router = build_router(state);

    // No PeerUid extension — must be rejected.
    let req = Request::builder()
        .method("GET")
        .uri("/api/v1/recall?q=test")
        .body(Body::empty())
        .unwrap();

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[cfg(unix)]
#[tokio::test]
async fn serve_uds_smoke_test() {
    use crate::server::uds_server::{bind_api_socket, serve_uds};

    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("smoke.sock");
    let registry_path = dir.path().join("registry.toml");

    let state = make_test_state(registry_path);
    let router = build_router(state);

    let listener = bind_api_socket(&sock_path).expect("bind");
    tokio::spawn(async move {
        serve_uds(listener, router).await.ok();
    });

    // Give the accept loop a moment to start.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Connect from the same process (same UID = daemon_uid).
    let stream = tokio::net::UnixStream::connect(&sock_path)
        .await
        .expect("connect");

    // Send a minimal HTTP/1.1 request. No X-Agent-Root → 400 after peer-uid passes.
    // The exact status just confirms the accept loop is wired end-to-end.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = stream;
    stream
        .write_all(
            b"GET /api/v1/recall?q=test HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("write request");

    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read response");
    let response_str = String::from_utf8_lossy(&response);
    // peer_uid passes (same process UID), agent_root_middleware rejects with 400
    assert!(
        response_str.contains("400") || response_str.contains("404"),
        "expected 400 or 404, got: {response_str}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn bind_api_socket_creates_0600_socket() {
    use crate::server::uds_server::bind_api_socket;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("api.sock");

    let _listener = bind_api_socket(&sock_path).expect("bind_api_socket should succeed");

    let mode = std::fs::metadata(&sock_path)
        .expect("socket file must exist")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "socket perms should be 0600, got {:o}", mode);
}

#[cfg(unix)]
#[tokio::test]
async fn serve_uds_rejects_mismatched_daemon_uid() {
    use crate::server::uds_server::{bind_api_socket, serve_uds};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("reject.sock");
    let registry_path = dir.path().join("registry.toml");

    // daemon_uid deliberately wrong — current process sends its real UID via
    // SO_PEERCRED; the middleware compares against this value and must return 403.
    let wrong_uid = nix::unistd::Uid::current().as_raw().wrapping_add(1);
    let state = AppState {
        registry: Arc::new(RegistryCache::new(registry_path.clone())),
        registry_path,
        supervisor: Arc::new(Supervisor::for_backpressure_test().0),
        runtimes: Arc::new(Mutex::new(ProjectResourceMap::with_defaults())),
        opening: Default::default(),
        daemon_uid: wrong_uid,
        primary: None,
        auth_json: None,
    };
    let router = build_router(state);

    let listener = bind_api_socket(&sock_path).expect("bind");
    tokio::spawn(async move {
        serve_uds(listener, router).await.ok();
    });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let mut stream = tokio::net::UnixStream::connect(&sock_path)
        .await
        .expect("connect");
    stream
        .write_all(
            b"GET /api/v1/recall?q=test HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("write request");

    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read response");
    let response_str = String::from_utf8_lossy(&response);
    assert!(
        response_str.contains("403"),
        "expected 403 for mismatched UID, got: {response_str}"
    );
}

// ── GET /api/v1/preferences (WEG-82) ─────────────────────────────────────────

/// Absent PREFERENCES.md → 200, empty body, no truncation headers.
#[tokio::test]
async fn preferences_absent_returns_200_empty() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    // Deliberately do not write PREFERENCES.md.
    let state = make_test_state(registry_path);
    let router = build_router(state);

    let req = with_peer_uid(
        Request::builder()
            .method("GET")
            .uri("/api/v1/preferences")
            .agent_root(root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers().get("x-dreamd-truncated").is_none(),
        "absent file must not set X-Dreamd-Truncated"
    );
    let json = body_json(resp).await;
    assert_eq!(
        json["body"],
        serde_json::json!(""),
        "body must be empty string"
    );
    assert_eq!(
        json["last_modified"],
        serde_json::json!(null),
        "last_modified must be null"
    );
}

/// PREFERENCES.md within `PREFERENCES_SIZE_CAP` (16 KiB) → full body returned,
/// no truncation headers.
#[tokio::test]
async fn preferences_small_file_returns_full_body() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    // Create .agent/personal/ and write a small PREFERENCES.md.
    let agent_root = crate::layout::AgentRoot::new(dir.path());
    let pref_path = agent_root.preferences_md();
    std::fs::create_dir_all(pref_path.parent().unwrap()).unwrap();
    let content = "# My Preferences\n\nI prefer concise answers.\n";
    std::fs::write(&pref_path, content).unwrap();

    let state = make_test_state(registry_path);
    let router = build_router(state);

    let req = with_peer_uid(
        Request::builder()
            .method("GET")
            .uri("/api/v1/preferences")
            .agent_root(root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers().get("x-dreamd-truncated").is_none(),
        "small file must not set X-Dreamd-Truncated"
    );
    let json = body_json(resp).await;
    assert_eq!(
        json["body"].as_str().unwrap(),
        content,
        "body must match file contents exactly"
    );
    assert!(
        json["last_modified"].as_str().is_some(),
        "last_modified must be a non-null RFC 3339 string"
    );
}

/// PREFERENCES.md over `PREFERENCES_SIZE_CAP` → truncated body, truncation
/// headers set.
#[tokio::test]
async fn preferences_large_file_returns_truncated() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    let agent_root = crate::layout::AgentRoot::new(dir.path());
    let pref_path = agent_root.preferences_md();
    std::fs::create_dir_all(pref_path.parent().unwrap()).unwrap();

    // Write exactly PREFERENCES_SIZE_CAP + 1 bytes (all ASCII 'x').
    let oversized = vec![b'x'; PREFERENCES_SIZE_CAP + 1];
    std::fs::write(&pref_path, &oversized).unwrap();

    let state = make_test_state(registry_path);
    let router = build_router(state);

    let req = with_peer_uid(
        Request::builder()
            .method("GET")
            .uri("/api/v1/preferences")
            .agent_root(root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    assert_eq!(
        resp.headers()
            .get("x-dreamd-truncated")
            .and_then(|v| v.to_str().ok()),
        Some("true"),
        "X-Dreamd-Truncated must be 'true'"
    );
    assert_eq!(
        resp.headers()
            .get("x-dreamd-original-size")
            .and_then(|v| v.to_str().ok()),
        Some((PREFERENCES_SIZE_CAP + 1).to_string().as_str()),
        "X-Dreamd-Original-Size must equal the full file size"
    );

    let json = body_json(resp).await;
    assert_eq!(
        json["body"].as_str().unwrap().len(),
        PREFERENCES_SIZE_CAP,
        "truncated body must be exactly PREFERENCES_SIZE_CAP bytes"
    );
}

/// A registry for a fresh project, its `personal/` folder, and a router.
fn preferences_fixture() -> (tempfile::TempDir, String, std::path::PathBuf, axum::Router) {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap().to_string();
    write_registry(&registry_path, &root_str);
    let pref_path = crate::layout::AgentRoot::new(dir.path()).preferences_md();
    std::fs::create_dir_all(pref_path.parent().unwrap()).unwrap();
    let router = build_router(make_test_state(registry_path));
    (dir, root_str, pref_path, router)
}

/// `GET /api/v1/preferences` for `root`, with the time it took.
async fn get_preferences_timed(
    router: axum::Router,
    root: &str,
) -> (axum::response::Response, std::time::Duration) {
    let req = with_peer_uid(
        Request::builder()
            .method("GET")
            .uri("/api/v1/preferences")
            .agent_root(root)
            .body(Body::empty())
            .unwrap(),
    );
    let started = std::time::Instant::now();
    let resp = router.into_service().oneshot(req).await.unwrap();
    (resp, started.elapsed())
}

/// The `error` string of a `500` answer.
async fn error_text(resp: axum::response::Response) -> String {
    let json = body_json(resp).await;
    json["error"].as_str().unwrap_or_default().to_string()
}

/// DRM-120 test 5: a FIFO at `PREFERENCES.md` is refused at once. A helper
/// opens the FIFO for writing from 3 s to 6 s, which frees an `open` that
/// blocked on it, so the base fails this test instead of hanging.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn preferences_fifo_is_refused_at_once() {
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (_dir, root, pref_path, router) = preferences_fixture();
    nix::unistd::mkfifo(&pref_path, nix::sys::stat::Mode::S_IRWXU).expect("mkfifo");

    let done = Arc::new(AtomicBool::new(false));
    let helper = {
        let done = Arc::clone(&done);
        let fifo = pref_path.clone();
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            while started.elapsed() < std::time::Duration::from_secs(6) {
                if done.load(Ordering::Relaxed) {
                    return;
                }
                if started.elapsed() >= std::time::Duration::from_secs(3) {
                    // A writer frees a reader blocked in `open`; ENXIO while
                    // no reader has it open.
                    let _ = std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(nix::libc::O_NONBLOCK)
                        .open(&fifo);
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        })
    };

    let (resp, took) = get_preferences_timed(router, &root).await;
    done.store(true, Ordering::Relaxed);
    helper.join().unwrap();

    assert!(took < std::time::Duration::from_secs(2), "took {took:?}");
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let error = error_text(resp).await;
    assert!(error.contains("not a regular file"), "{error}");
}

/// DRM-120 test 6: a `PREFERENCES.md` symlink is followed only within
/// `personal/`.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn preferences_outside_personal_is_refused() {
    let (dir, root, pref_path, router) = preferences_fixture();

    // A regular file outside `personal/`.
    let outside = dir.path().join("outside.md");
    std::fs::write(&outside, "private\n").unwrap();
    std::os::unix::fs::symlink(&outside, &pref_path).unwrap();
    let (resp, _) = get_preferences_timed(router.clone(), &root).await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let error = error_text(resp).await;
    assert!(error.contains("resolves outside"), "{error}");

    // A device outside `personal/`, answered at once.
    std::fs::remove_file(&pref_path).unwrap();
    std::os::unix::fs::symlink("/dev/zero", &pref_path).unwrap();
    let (resp, took) = get_preferences_timed(router.clone(), &root).await;
    assert!(took < std::time::Duration::from_secs(2), "took {took:?}");
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let error = error_text(resp).await;
    assert!(error.contains("resolves outside"), "{error}");

    // A file within `personal/` is served.
    std::fs::remove_file(&pref_path).unwrap();
    let notes = pref_path.parent().unwrap().join("notes.md");
    std::fs::write(&notes, "# Notes\n").unwrap();
    std::os::unix::fs::symlink(&notes, &pref_path).unwrap();
    let (resp, _) = get_preferences_timed(router, &root).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert_eq!(json["body"], serde_json::json!("# Notes\n"));
}

/// DRM-120 test 7 (LP-HTTP-14): the body is UTF-8 cut at a character
/// boundary, and `x-dreamd-lossy` marks replaced bytes.
#[tokio::test(flavor = "multi_thread")]
async fn preferences_body_is_bounded_utf8() {
    let (_dir, root, pref_path, router) = preferences_fixture();

    let mut content = "x".repeat(16_383);
    content.push('€');
    std::fs::write(&pref_path, &content).unwrap();
    let (resp, _) = get_preferences_timed(router.clone(), &root).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let header = |resp: &axum::response::Response, name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    assert_eq!(header(&resp, "x-dreamd-truncated").as_deref(), Some("true"));
    assert_eq!(
        header(&resp, "x-dreamd-original-size").as_deref(),
        Some("16386")
    );
    assert_eq!(header(&resp, "x-dreamd-lossy"), None);
    let json = body_json(resp).await;
    assert_eq!(json["body"].as_str().unwrap().len(), 16_383);

    std::fs::write(&pref_path, b"ok \xff end\n").unwrap();
    let (resp, _) = get_preferences_timed(router, &root).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header(&resp, "x-dreamd-lossy").as_deref(), Some("true"));
}

/// Missing X-Agent-Root header → 400.
#[tokio::test]
async fn preferences_missing_agent_root_header_400() {
    let dir = tempfile::tempdir().unwrap();
    let state = make_test_state(dir.path().join("registry.toml"));
    let router = build_router(state);

    let req = with_peer_uid(
        Request::builder()
            .method("GET")
            .uri("/api/v1/preferences")
            // deliberately omitting x-agent-root
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// X-Agent-Root present but path not in registry → 404.
#[tokio::test]
async fn preferences_unregistered_root_404() {
    let dir = tempfile::tempdir().unwrap();
    // Registry file is absent entirely — `RegistryCache::resolve` returns Ok(None).
    let state = make_test_state(dir.path().join("registry.toml"));
    let router = build_router(state);

    let req = with_peer_uid(
        Request::builder()
            .method("GET")
            .uri("/api/v1/preferences")
            .agent_root(dir.path().to_str().unwrap())
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// ── POST /api/v1/dream (WEG-70) ──────────────────────────────────────────────

/// Happy path: non-empty JSONL, POST /api/v1/dream → 200 {"status":"ok"}.
#[tokio::test]
async fn dream_happy_path_returns_200() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    // Scaffold minimal .agent/ with one learning in the episodic JSONL.
    let agent_root = AgentRoot::new(dir.path());
    let jsonl_path = agent_root.episodic_jsonl();
    std::fs::create_dir_all(jsonl_path.parent().unwrap()).unwrap();
    // Also create the .dreamd/ dir so WAL can write state.json.
    std::fs::create_dir_all(agent_root.dreamd_dir()).unwrap();
    std::fs::write(
            &jsonl_path,
            b"{\"schema_version\":\"1.0.0\",\"id\":\"evt_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"pain\":5.0,\"importance\":5.0,\"pinned\":false,\"skill_action\":\"rust.test\",\"source_harness\":\"test\",\"content\":\"test content\",\"recurrence\":0}\n",
        )
        .unwrap();

    // Real coordinator: the dream cycle routes through it (WEG-271), so the
    // mock backpressure supervisor would reject the dispatch.
    let state = make_real_state(dir.path(), registry_path);
    let router = build_router(state);

    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/dream")
            .agent_root(root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert_eq!(json["status"], serde_json::json!("ok"));
    // BZR-1467 test 25: the phase ran, and a tempdir has no repo above it.
    assert_eq!(
        json["autobiography"]["outcome"],
        serde_json::json!("no_repo")
    );
}

/// BZR-1467 test 24: a hand edit the baseline does not explain holds the
/// commit, and the 200 body says so and names the file.
#[tokio::test]
async fn dream_reports_a_held_autobiography_commit() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    let agent_root = AgentRoot::new(dir.path());
    let jsonl_path = agent_root.episodic_jsonl();
    std::fs::create_dir_all(jsonl_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(agent_root.semantic_dir()).unwrap();
    std::fs::create_dir_all(agent_root.dreamd_dir()).unwrap();
    std::fs::write(
            &jsonl_path,
            b"{\"schema_version\":\"1.0.0\",\"id\":\"evt_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"pain\":5.0,\"importance\":5.0,\"pinned\":false,\"skill_action\":\"rust.test\",\"source_harness\":\"test\",\"content\":\"test content\",\"recurrence\":0}\n",
        )
        .unwrap();
    std::fs::write(agent_root.lessons_md(), b"lessons a cycle wrote\n").unwrap();

    // The user committed both files, and the last cycle recorded them.
    let repo = git2::Repository::init(dir.path()).unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_path(std::path::Path::new(".agent/semantic/LESSONS.md"))
        .unwrap();
    index
        .add_path(std::path::Path::new(
            ".agent/episodic/AGENT_LEARNINGS.jsonl",
        ))
        .unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("user", "user@example.com").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "initial", &tree, &[])
        .unwrap();
    let baseline = crate::autobiography::capture_baseline(&agent_root).unwrap();
    crate::daemon_state::update_daemon_state(&agent_root, |s| {
        s.autobiography_baseline = Some(baseline)
    })
    .unwrap();
    std::fs::write(agent_root.lessons_md(), b"my hand edit\n").unwrap();

    let state = make_real_state(dir.path(), registry_path);
    let router = build_router(state);
    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/dream")
            .agent_root(root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // DRM-115: the cycle also kept the hand edit, and says so.
    let held = crate::dream_cycle::LessonHold {
        reason: "user_dirty_tree",
        file: ".agent/semantic/LESSONS.md".to_string(),
    };
    assert_eq!(
        body_json(resp).await,
        serde_json::json!({
            "status": "ok",
            "autobiography": {
                "outcome": "skipped",
                "reason": "user_dirty_tree",
                "files": [".agent/semantic/LESSONS.md"],
            },
            "lesson_held": {
                "reason": "user_dirty_tree",
                "file": ".agent/semantic/LESSONS.md",
            },
            "notices": [crate::dream_cycle::lesson_held_notice(&held)],
        })
    );
    assert_eq!(
        std::fs::read(agent_root.lessons_md()).unwrap(),
        b"my hand edit\n"
    );
    assert_eq!(
        repo.head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .message()
            .unwrap(),
        "initial"
    );
}

/// BZR-1532: a cycle that fails before its commit point sets `failed`, so the
/// next `POST /api/v1/dream` runs instead of answering 409.
#[tokio::test]
async fn dream_after_a_failed_cycle_runs_instead_of_409() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap().to_owned();
    write_registry(&registry_path, &root_str);

    let agent_root = AgentRoot::new(dir.path());
    let jsonl_path = agent_root.episodic_jsonl();
    std::fs::create_dir_all(jsonl_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(agent_root.dreamd_dir()).unwrap();
    std::fs::write(
        &jsonl_path,
        b"{\"schema_version\":\"1.0.0\",\"id\":\"evt_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"pain\":5.0,\"importance\":5.0,\"pinned\":false,\"skill_action\":\"rust.test\",\"source_harness\":\"test\",\"content\":\"test content\",\"recurrence\":0}\n",
    )
    .unwrap();

    let state = make_real_state(dir.path(), registry_path);
    std::fs::create_dir_all(agent_root.lessons_md()).unwrap();
    let router = build_router(state);

    let post = |router: &axum::Router| {
        router.clone().oneshot(with_peer_uid(
            Request::builder()
                .method("POST")
                .uri("/api/v1/dream")
                .agent_root(&root_str)
                .header(
                    crate::dream_cycle::NO_LLM_HEADER,
                    crate::dream_cycle::NO_LLM_HEADER_VALUE,
                )
                .body(Body::empty())
                .unwrap(),
        ))
    };

    let first = post(&router).await.unwrap();
    assert_eq!(first.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let second = post(&router).await.unwrap();
    assert_eq!(second.status(), StatusCode::INTERNAL_SERVER_ERROR);

    assert_eq!(
        crate::wal::read_last_cycle_status(&agent_root).unwrap(),
        "failed"
    );
    assert!(
        !agent_root.stage_dir().exists(),
        "the stage root is removed"
    );

    std::fs::remove_dir(agent_root.lessons_md()).unwrap();
    let third = post(&router).await.unwrap();
    assert_eq!(third.status(), StatusCode::OK);
}

/// 409 guard: state.json with "in_progress" → 409.
#[tokio::test]
async fn dream_in_progress_returns_409() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    let agent_root = AgentRoot::new(dir.path());
    std::fs::create_dir_all(agent_root.dreamd_dir()).unwrap();
    let state = make_test_state(registry_path);
    // The project's writer is live first: its runtime holds the project writer
    // lock, so the status below belongs to a running cycle, not a stale one
    // (taking the lock resets a stale `in_progress` with no WAL).
    let canonical = std::fs::canonicalize(dir.path()).unwrap();
    state
        .with_index_handle(&canonical, |_| ())
        .await
        .expect("open the project's runtime");

    // Write state.json with "in_progress" status to simulate a running cycle.
    std::fs::write(
        agent_root.state_json(),
        b"{\"schema_version\":\"1.0\",\"last_dream_cycle_status\":\"in_progress\"}\n",
    )
    .unwrap();

    let router = build_router(state);

    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/dream")
            .agent_root(root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

/// Empty JSONL: POST /api/v1/dream → 200, LESSONS.md not created.
///
/// An empty JSONL promotes no cluster, so the cycle's plan writes no
/// LESSONS.md.
#[tokio::test]
async fn dream_empty_jsonl_returns_200_no_lessons_md() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap();
    write_registry(&registry_path, root_str);

    // Scaffold .agent/ with an empty JSONL.
    let agent_root = AgentRoot::new(dir.path());
    let jsonl_path = agent_root.episodic_jsonl();
    std::fs::create_dir_all(jsonl_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(agent_root.dreamd_dir()).unwrap();
    std::fs::write(&jsonl_path, b"").unwrap();

    // Real coordinator: the dream cycle routes through it (WEG-271).
    let state = make_real_state(dir.path(), registry_path);
    let router = build_router(state);

    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/dream")
            .agent_root(root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert_eq!(json["status"], serde_json::json!("ok"));

    // LESSONS.md must not have been created for an empty JSONL.
    let lessons_path = agent_root.semantic_dir().join("LESSONS.md");
    assert!(
        !lessons_path.exists(),
        "LESSONS.md must not be created when JSONL is empty"
    );
}

/// A dream cycle must not orphan the coordinator's append fd (WEG-271).
/// After the cycle replaces AGENT_LEARNINGS.jsonl by atomic rename, a
/// subsequent POST /learn must land on the live inode (the file at the
/// path), not the unlinked inode a stale fd would point at.
///
/// Learning #1 is dated > 90 days in the past so the decay pruner archives
/// it and the commit renames a new JSONL into place — the rename a stale fd
/// would miss. (A single fresh learning would not decay and would trigger no
/// rename, so the defect could not show.) Learning #2 is appended after the
/// cycle; through a stale fd it would land in the orphaned inode and never
/// appear in the on-disk file.
///
/// Learning #1 is seeded directly on disk: `POST /learn` server-stamps
/// `timestamp` with `Utc::now()`, which would defeat the >90d decay precondition.
#[tokio::test]
async fn dream_cycle_does_not_orphan_coordinator_append_fd() {
    let dir = tempfile::tempdir().unwrap();
    let agent_root = AgentRoot::new(dir.path());
    std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();
    std::fs::create_dir_all(agent_root.dreamd_dir()).unwrap();

    // Learning #1 — timestamp > 90 days old so the decay pruner archives it,
    // forcing the rewrite-by-rename that orphans the coordinator fd.
    let learning1 = AgentLearning {
        x_source: None,
        schema_version: "1.0.0".to_owned(),
        id: EventId::parse(&format!("evt_{SAMPLE_ULID}")).unwrap(),
        timestamp: DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc),
        pain: 5.0,
        importance: 5.0,
        pinned: false,
        skill_action: "rust::regression".to_owned(),
        source_harness: "test-harness".to_owned(),
        content: "first-learning-pre-dream".to_owned(),
    };
    let line = serde_json::to_string(&learning1).unwrap();
    std::fs::write(agent_root.episodic_jsonl(), format!("{line}\n")).unwrap();

    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap().to_owned();
    write_registry(&registry_path, &root_str);
    let state = make_real_state(dir.path(), registry_path);
    let router = build_router(state);
    let dream_resp = router
        .clone()
        .into_service()
        .oneshot(with_peer_uid(
            Request::builder()
                .method("POST")
                .uri("/api/v1/dream")
                .agent_root(&root_str)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(dream_resp.status(), StatusCode::OK);

    // Confirm a rename actually happened (so this test really exercises the
    // bug): the decayed record was archived to a snapshot file.
    let snapshots: Vec<_> = std::fs::read_dir(agent_root.snapshots_dir())
        .expect("snapshots dir exists after decay")
        .filter_map(Result::ok)
        .collect();
    assert!(
        !snapshots.is_empty(),
        "decay must have archived learning #1 (proves the JSONL was renamed)"
    );

    // Learning #2 — appended after the cycle. The marker is distinctive and
    // redaction-safe.
    const MARKER: &str = "second-learning-after-dream-marker";
    let body2 = serde_json::json!({
        "schema_version": "1.0.0",
        "id": format!("evt_{SAMPLE_ULID}"),
        "timestamp": "2026-06-19T12:00:00Z",
        "pain": 5.0,
        "importance": 5.0,
        "skill_action": "rust::regression",
        "source_harness": "test-harness",
        "content": MARKER
    });
    let resp2 = router
        .into_service()
        .oneshot(with_peer_uid(
            Request::builder()
                .method("POST")
                .uri("/api/v1/learn")
                .agent_root(&root_str)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body2).unwrap()))
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::CREATED);

    // The on-disk JSONL (live inode at the path) must contain learning #2.
    // Pre-fix the coordinator's stale fd wrote it to the orphaned inode, so
    // the path's file did not contain the marker.
    let on_disk = std::fs::read_to_string(agent_root.episodic_jsonl()).expect("read live JSONL");
    assert!(
        on_disk.contains(MARKER),
        "learning #2 must be in the live JSONL after a dream cycle (fd not orphaned); \
             on-disk contents: {on_disk:?}"
    );
}

/// The coordinator's open cycle is the daemon's in-progress guard (BZR-1241).
/// While a prepared cycle's ticket is alive, `POST /dream` is 409; once the
/// ticket drops, the next one runs.
#[tokio::test]
async fn dream_while_a_prepared_cycle_is_live_returns_409() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root_str = dir.path().to_str().unwrap().to_owned();
    write_registry(&registry_path, &root_str);
    let agent_root = AgentRoot::new(dir.path());
    std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();
    std::fs::create_dir_all(agent_root.dreamd_dir()).unwrap();
    std::fs::write(agent_root.episodic_jsonl(), b"").unwrap();

    let state = make_real_state(dir.path(), registry_path);
    let canonical = std::fs::canonicalize(dir.path()).unwrap();
    let supervisor = state
        .resolve_supervisor(&canonical)
        .await
        .expect("the project's supervisor");
    let (prepare_tx, prepare_rx) = oneshot::channel();
    supervisor
        .sender()
        .send(MemoryCoordinatorMsg::PrepareCycle {
            now_sec: 1_780_000_000,
            max_lessons: 1,
            response_tx: prepare_tx,
        })
        .await
        .unwrap();
    let prepared = prepare_rx.await.unwrap().expect("prepare");

    let router = build_router(state);
    let dream = || {
        with_peer_uid(
            Request::builder()
                .method("POST")
                .uri("/api/v1/dream")
                .agent_root(&root_str)
                .header(crate::client::NO_LLM_HEADER, "1")
                .body(Body::empty())
                .unwrap(),
        )
    };

    let resp = router
        .clone()
        .into_service()
        .oneshot(dream())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let json = body_json(resp).await;
    assert_eq!(json["error"], serde_json::json!("dream cycle in progress"));

    drop(prepared);
    let resp = router.into_service().oneshot(dream()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

// ── Daemon shares one index handle between append and recall (WEG-264) ───────

/// The daemon wires the coordinator's `indexer_tx` to the *same*
/// `TantivyIndexHandle` that recall reads (the pinned primary). A learning
/// appended through the coordinator therefore becomes visible to recall
/// once that handle commits — no second handle, no stale empty reader. With
/// `indexer_tx = None` the live append would never be indexed, and a recall
/// that opened its own handle would read an index the append never reaches.
///
/// The commit is driven by `flush().await` plus one reader reload, not by
/// polling the cadence ticker (BZR-170). The cadence is set far past the
/// test's lifetime so the only commit is the one this test asks for.
#[tokio::test]
async fn daemon_primary_handle_shares_index_between_append_and_recall() {
    use crate::server::tantivy_handle::TantivyIndexHandle;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let agent_root = AgentRoot::new(dir.path());
    std::fs::create_dir_all(agent_root.episodic_dir()).unwrap();
    let canonical_root = std::fs::canonicalize(dir.path()).unwrap();

    // Cadence far past the test's lifetime: the ticker never commits, so the
    // explicit `flush` below is the only commit.
    let lock = writer_lock(&agent_root);
    let primary = Arc::new(
        TantivyIndexHandle::open(&agent_root, &lock, Duration::from_secs(3600))
            .expect("open primary handle"),
    );
    // Coordinator is wired to the *same* handle's indexer.
    let supervisor = Supervisor::start(&agent_root, &lock, 8, Some(primary.sender()))
        .expect("start supervisor with indexer");

    let registry_path = dir.path().join("registry.toml");
    write_registry(&registry_path, &canonical_root.to_string_lossy());
    let state = AppState::new(
        registry_path,
        supervisor,
        nix::unistd::Uid::current().as_raw(),
    )
    .with_primary(canonical_root.clone(), Arc::clone(&primary));

    // Append a learning through the coordinator (durable JSONL + indexer).
    let learning = AgentLearning {
        x_source: None,
        schema_version: "1.0.0".to_string(),
        id: EventId::parse(&format!("evt_{SAMPLE_ULID}")).unwrap(),
        timestamp: DateTime::parse_from_rfc3339("2026-06-04T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc),
        pain: 7.0,
        importance: 8.0,
        pinned: false,
        skill_action: "rust.build.zlorp".to_string(),
        source_harness: "claude-code".to_string(),
        content: "zlorp aarch64 needs the ring-prebuilt feature".to_string(),
    };
    let (tx, rx) = oneshot::channel();
    state
        .supervisor
        .try_send(MemoryCoordinatorMsg::AppendLearning {
            evidence: crate::labels::AppendEvidence::in_process(),
            learning,
            client_dedup_key: None,
            response_tx: tx,
        })
        .await
        .expect("send append");
    rx.await.expect("recv append").expect("append ok");

    // The coordinator awaited its `IndexerMsg::Append` send before replying,
    // and the indexer channel is FIFO, so this flush commits that append.
    primary.flush().await.expect("flush primary index");

    let (_, schema_fields) = crate::index::build_schema();
    let now_sec = chrono::Utc::now().timestamp();
    let reader = state
        .with_index_handle(&canonical_root, |h| h.reader().clone())
        .await
        .expect("resolve primary handle");
    reader.reload().expect("reload reader after flush");
    let results = crate::recall(
        &reader,
        &schema_fields,
        "zlorp aarch64 ring-prebuilt",
        5,
        now_sec,
    )
    .expect("recall");
    let top = results
        .first()
        .expect("recall must surface the appended row after flush + reload");
    assert!(
        top.content.contains("ring-prebuilt"),
        "recall returned a row but not the expected content: {:?}",
        top.content
    );
}

// ── Per-project Supervisor routing (WEG-272) ─────────────────────────────────

/// Build a daemon-shaped state with two registered projects: the pinned
/// boot project A (real coordinator + pinned primary index, short commit
/// cadence) and a second project B reachable only via `runtimes`
/// routing. Mirrors how `run_watch` composes the daemon. Both projects have a
/// `.agent/`, as `dreamd init` leaves them. Returns
/// `(dir_a, dir_b, canonical_a, canonical_b, state)`; keep both dirs alive.
fn make_routing_state() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    PathBuf,
    PathBuf,
    AppState,
) {
    use crate::server::tantivy_handle::TantivyIndexHandle;
    use std::time::Duration;

    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let canonical_a = std::fs::canonicalize(dir_a.path()).unwrap();
    let canonical_b = std::fs::canonicalize(dir_b.path()).unwrap();

    // Registry holds both canonical roots (canonicalized to match the
    // middleware's `RegistryCache::resolve` lookup).
    let registry_path = dir_a.path().join("registry.toml");
    let body = format!(
        "[[projects]]\nroot = \"{}\"\n[[projects]]\nroot = \"{}\"\n",
        canonical_a.to_string_lossy(),
        canonical_b.to_string_lossy(),
    );
    std::fs::write(&registry_path, body).unwrap();

    std::fs::create_dir_all(AgentRoot::new(canonical_b.clone()).agent_dir()).unwrap();

    // Boot project A: pinned primary handle (short cadence so the daemon's
    // own recall path stays fast) + a real coordinator wired to it, under A's
    // project writer lock.
    let agent_root_a = AgentRoot::new(canonical_a.clone());
    std::fs::create_dir_all(agent_root_a.agent_dir()).unwrap();
    let lock_a = writer_lock(&agent_root_a);
    let primary = Arc::new(
        TantivyIndexHandle::open(&agent_root_a, &lock_a, Duration::from_millis(100))
            .expect("open primary handle for A"),
    );
    let supervisor = Supervisor::start(&agent_root_a, &lock_a, 8, Some(primary.sender()))
        .expect("start A coordinator");

    let state = AppState::new(
        registry_path,
        supervisor,
        nix::unistd::Uid::current().as_raw(),
    )
    .with_primary(canonical_a.clone(), primary);

    (dir_a, dir_b, canonical_a, canonical_b, state)
}

/// Plant a crash a pre-1.2.0 binary left on `project_root`: a legacy `intents`
/// WAL with a partial tmp and no `Commit`, which this binary still recovers the
/// old way.
fn plant_mid_cycle_crash(project_root: &std::path::Path) -> AgentRoot {
    use crate::wal::{DreamWal, WalIntent};

    std::fs::create_dir_all(project_root.join(".agent/.dreamd")).unwrap();
    let root = AgentRoot::new(project_root);

    let tmp_path = root.episodic_jsonl().with_extension("tmp");
    std::fs::create_dir_all(tmp_path.parent().unwrap()).unwrap();
    std::fs::write(&tmp_path, b"partial write\n").unwrap();

    let wal = DreamWal {
        schema_version: "1.0".to_string(),
        intents: vec![WalIntent::PruneEpisodicMemory {
            temp_file_path: tmp_path.to_string_lossy().into_owned(),
        }],
    };
    std::fs::write(
        root.wal_path(),
        serde_json::to_string_pretty(&wal).unwrap().as_bytes(),
    )
    .unwrap();

    let state = serde_json::json!({
        "schema_version": "1.0",
        "last_dream_cycle_status": "in_progress",
        "last_dream_cycle_at": null,
    });
    std::fs::write(
        root.state_json(),
        serde_json::to_string_pretty(&state).unwrap(),
    )
    .unwrap();

    root
}

/// WEG-60: lazy per-project open must recover a stale WAL before starting
/// the coordinator for a non-boot project.
#[tokio::test]
async fn lazy_resolve_recovers_mid_cycle_wal_on_project_b() {
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state();
    let root_b = plant_mid_cycle_crash(&canonical_b);

    assert!(root_b.wal_path().exists(), "precondition: WAL must exist");

    state
        .resolve_supervisor(&canonical_b)
        .await
        .expect("resolve_supervisor must recover and start B");

    assert!(
        !root_b.wal_path().exists(),
        "WAL must be removed after lazy recovery"
    );
    assert!(
        !root_b.episodic_jsonl().with_extension("tmp").exists(),
        ".jsonl.tmp must be removed after lazy recovery"
    );
    let recovered: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root_b.state_json()).unwrap()).unwrap();
    assert_eq!(recovered["last_dream_cycle_status"], "failed");
}

/// A WAL opened after B's coordinator is live belongs to a running cycle, not
/// a crashed one. A later request for B must not recover it away.
#[tokio::test]
async fn resolve_supervisor_leaves_a_live_projects_wal_alone() {
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state();
    state
        .resolve_supervisor(&canonical_b)
        .await
        .expect("first resolve starts B");
    let root_b = AgentRoot::new(&canonical_b);
    // B's running cycle has reached its commit point: its redo WAL is on disk.
    std::fs::write(
        root_b.wal_path(),
        r#"{"schema_version":"1.0","format":"redo/1","renames":[],"unlinks":[],"edges":[]}"#,
    )
    .expect("B's running cycle writes its redo WAL");
    state
        .resolve_supervisor(&canonical_b)
        .await
        .expect("second resolve reuses B");
    assert!(
        root_b.wal_path().exists(),
        "a request must not run recovery on a project whose coordinator is live"
    );
}

/// A live non-boot root resolves to the *same* coordinator on every request:
/// two coordinators on one JSONL corrupt it.
#[tokio::test]
async fn resolve_supervisor_returns_the_same_arc_for_a_live_root() {
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state();

    let first = state
        .resolve_supervisor(&canonical_b)
        .await
        .expect("first resolve starts B");
    let second = state
        .resolve_supervisor(&canonical_b)
        .await
        .expect("second resolve reuses B");

    assert!(
        Arc::ptr_eq(&first, &second),
        "a live root must return the same Arc — two coordinators on one JSONL corrupt it"
    );
    assert_eq!(state.runtimes.lock().unwrap().len(), 1);
}

/// [`make_routing_state`], with a `runtimes` map whose idle timeout is zero:
/// every entry is idle by the time the next request looks it up.
fn make_routing_state_idle_now() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    PathBuf,
    PathBuf,
    AppState,
) {
    use crate::server::ProjectResourceMapConfig;

    let (dir_a, dir_b, canonical_a, canonical_b, mut state) = make_routing_state();
    state.runtimes = Arc::new(Mutex::new(ProjectResourceMap::new(
        ProjectResourceMapConfig {
            capacity: 10,
            idle_timeout: std::time::Duration::ZERO,
        },
    )));
    (dir_a, dir_b, canonical_a, canonical_b, state)
}

/// Pins DRM-49: a request for a non-boot root whose runtime sat idle past the
/// timeout reuses that runtime. Releasing it and reopening at once was refused
/// by the writer lock the released tasks still held.
#[tokio::test]
async fn resolve_supervisor_reuses_an_idle_runtime() {
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state_idle_now();

    let first = state
        .resolve_supervisor(&canonical_b)
        .await
        .expect("first resolve starts B");
    let second = state
        .resolve_supervisor(&canonical_b)
        .await
        .expect("second resolve reuses idle B");

    assert!(
        Arc::ptr_eq(&first, &second),
        "an idle root must return the same Arc, not a reopened runtime"
    );
    assert_eq!(state.runtimes.lock().unwrap().len(), 1);
}

/// Pins DRM-50's wait on a released runtime (DRM-49 §8 H1): resolving C
/// releases idle B, and B's old tasks keep its writer lock until the executor
/// polls them. Asking for B again waits for them to end instead of being
/// refused by the daemon's own lock.
#[tokio::test]
async fn resolve_supervisor_reopens_a_project_released_a_moment_ago() {
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state_idle_now();
    let dir_c = tempfile::tempdir().unwrap();
    let canonical_c = std::fs::canonicalize(dir_c.path()).unwrap();
    std::fs::create_dir_all(AgentRoot::new(canonical_c.clone()).agent_dir()).unwrap();

    let first = state
        .resolve_supervisor(&canonical_b)
        .await
        .expect("first resolve starts B");
    let released = Arc::downgrade(&first);
    // Shadowing `first` with the weak reference would keep it alive.
    drop(first);

    state
        .resolve_supervisor(&canonical_c)
        .await
        .expect("resolving C releases idle B");
    assert!(
        released.upgrade().is_none(),
        "precondition: resolving C must release idle B"
    );

    state
        .resolve_supervisor(&canonical_b)
        .await
        .expect("B reopens once its released tasks end");
}

/// Pins DRM-49: the second `POST /learn` to an idle non-boot project gets 201,
/// not 500 `project writer lock is held by pid <own pid> (watch)`.
#[tokio::test]
async fn learn_to_an_idle_project_returns_201() {
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state_idle_now();
    let router = build_router(state.clone());

    const MARKERS: [&str; 2] = ["first idle marker drm49", "second idle marker drm49"];
    for marker in MARKERS {
        let body = sample_body("rust::routing", marker);
        let resp = router
            .clone()
            .into_service()
            .oneshot(with_peer_uid(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/learn")
                    .agent_root(canonical_b.to_str().unwrap())
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            ))
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            status,
            StatusCode::CREATED,
            "learn {marker:?} to idle B must succeed; body: {}",
            String::from_utf8_lossy(&bytes)
        );
    }

    let b_jsonl = std::fs::read_to_string(AgentRoot::new(canonical_b.clone()).episodic_jsonl())
        .expect("B's JSONL must exist after the appends");
    for marker in MARKERS {
        assert!(
            b_jsonl.contains(marker),
            "B's JSONL must contain {marker:?}; got: {b_jsonl:?}"
        );
    }
}

/// A learn for `root` with `token` as `X-Dreamd-Project-Token` (or none),
/// returning the status and body (DMD-131 tests).
async fn learn_with_token(
    router: &axum::Router,
    root: &std::path::Path,
    token: Option<&str>,
) -> (StatusCode, String) {
    let body = sample_body("rust::isolation", "dmd131 isolation marker");
    let mut builder = Request::builder()
        .method("POST")
        .uri("/api/v1/learn")
        .header("x-agent-root", root.to_str().unwrap())
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header(crate::project_token::PROJECT_TOKEN_HEADER, token);
    }
    let resp = router
        .clone()
        .into_service()
        .oneshot(with_peer_uid(
            builder
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        ))
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// DMD-131: a request for project B is refused without B's token, with A's
/// token, and with a malformed one. B's log is untouched by every refusal.
/// With B's own token it lands.
#[tokio::test]
async fn a_request_without_the_projects_token_is_refused() {
    let (_dir_a, _dir_b, canonical_a, canonical_b, state) = make_routing_state_idle_now();
    let router = build_router(state.clone());
    let token_a = crate::project_token::load_or_mint(&canonical_a)
        .unwrap()
        .as_hex();

    for presented in [None, Some(token_a.as_str()), Some("not-a-token")] {
        let (status, body) = learn_with_token(&router, &canonical_b, presented).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{presented:?}: {body}");
        assert!(
            body.contains(crate::project_token::PROJECT_TOKEN_REFUSED_PREFIX),
            "{body}"
        );
        assert!(!body.contains(&token_a), "a refusal never echoes a token");
    }
    let b_log = AgentRoot::new(canonical_b.clone()).episodic_jsonl();
    let before = std::fs::read_to_string(&b_log).unwrap_or_default();
    assert!(!before.contains("dmd131 isolation marker"));

    // The first refusal minted B's token into B's store; B's own caller reads it.
    let token_b = crate::project_token::read(&canonical_b)
        .unwrap()
        .expect("the daemon minted B's token")
        .as_hex();
    assert_ne!(token_a, token_b);
    let (status, body) = learn_with_token(&router, &canonical_b, Some(&token_b)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(std::fs::read_to_string(&b_log)
        .unwrap()
        .contains("dmd131 isolation marker"));
}

/// DMD-131: every project route is behind the token, not only learn.
#[tokio::test]
async fn every_project_route_needs_the_token() {
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state_idle_now();
    let router = build_router(state.clone());
    for (method, uri) in [
        ("GET", "/api/v1/recall?q=x&k=1"),
        ("GET", "/api/v1/preferences"),
        ("GET", "/api/v1/health"),
        ("POST", "/api/v1/dream"),
        ("POST", "/api/v1/migrate"),
        ("GET", "/api/v1/observability/salience"),
    ] {
        let resp = router
            .clone()
            .into_service()
            .oneshot(with_peer_uid(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("x-agent-root", canonical_b.to_str().unwrap())
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {uri}");
    }
}

/// DMD-131: a store whose token file was removed (`git clean -fdX`) gets a
/// new one on the next request, and the old token stops working.
#[tokio::test]
async fn a_removed_token_is_minted_again_and_the_old_one_is_refused() {
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state_idle_now();
    let router = build_router(state.clone());
    let old = crate::project_token::load_or_mint(&canonical_b)
        .unwrap()
        .as_hex();
    std::fs::remove_file(crate::project_token::token_path(&canonical_b)).unwrap();

    let (status, _) = learn_with_token(&router, &canonical_b, Some(&old)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let new = crate::project_token::read(&canonical_b)
        .unwrap()
        .expect("minted again")
        .as_hex();
    assert_ne!(old, new);
    let (status, body) = learn_with_token(&router, &canonical_b, Some(&new)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// One request for `root` through `router` (DRM-50 tests), with
/// `x-agent-root` set and, when there is a body, `content-type:
/// application/json`. Returns the status and the body text.
async fn request_for(
    router: &axum::Router,
    method: &str,
    uri: &str,
    root: &std::path::Path,
    body: Option<serde_json::Value>,
) -> (StatusCode, String) {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .agent_root(root.to_str().unwrap());
    let req = match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap())),
        None => builder.body(Body::empty()),
    }
    .unwrap();
    let resp = router
        .clone()
        .into_service()
        .oneshot(with_peer_uid(req))
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// `POST /api/v1/learn` of `content` for `root` (DRM-50 tests).
async fn learn_for(
    router: &axum::Router,
    root: &std::path::Path,
    content: &str,
) -> (StatusCode, String) {
    let body = sample_body("rust::routing", content);
    request_for(router, "POST", "/api/v1/learn", root, Some(body)).await
}

/// Pins DRM-50's gate: learns that reach a project the daemon has not loaded
/// at the same moment share one open of it, and every one is saved. Without
/// the gate, every learn but the first got 500 `project writer lock is held by
/// pid <own pid> (watch)`: the first one's open held the lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_learns_to_an_unloaded_project_all_succeed() {
    const N: usize = 8;
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state();
    let router = build_router(state.clone());
    let barrier = Arc::new(tokio::sync::Barrier::new(N));

    let tasks: Vec<_> = (0..N)
        .map(|i| {
            let router = router.clone();
            let barrier = Arc::clone(&barrier);
            let root = canonical_b.clone();
            tokio::spawn(async move {
                let marker = format!("concurrent first marker drm50 {i}");
                barrier.wait().await;
                let (status, body) = learn_for(&router, &root, &marker).await;
                (marker, status, body)
            })
        })
        .collect();
    let mut results = Vec::with_capacity(N);
    for task in tasks {
        results.push(task.await.expect("learn task"));
    }

    let failures: Vec<_> = results
        .iter()
        .filter(|(_, status, _)| *status != StatusCode::CREATED)
        .collect();
    assert!(
        failures.is_empty(),
        "every concurrent first learn to B must get 201; failures (marker, status, body): \
         {failures:#?}"
    );
    let b_jsonl = std::fs::read_to_string(AgentRoot::new(canonical_b.clone()).episodic_jsonl())
        .expect("B's JSONL must exist after the appends");
    for (marker, _, _) in &results {
        assert!(
            b_jsonl.contains(marker.as_str()),
            "B's JSONL must contain {marker:?}; got: {b_jsonl:?}"
        );
    }
    assert_eq!(state.runtimes.lock().unwrap().len(), 1);
}

/// Pins DRM-50's gate for every resolver: concurrent first requests of each
/// kind that opens a runtime (learn, recall, health, dream, salience) share
/// one open of an unloaded project instead of being refused by its writer
/// lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_requests_of_every_kind_succeed() {
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state();
    let router = build_router(state.clone());
    let requests: Vec<(&'static str, &'static str, Option<serde_json::Value>)> = vec![
        (
            "POST",
            "/api/v1/learn",
            Some(sample_body("rust::routing", "kinds marker drm50 one")),
        ),
        (
            "POST",
            "/api/v1/learn",
            Some(sample_body("rust::routing", "kinds marker drm50 two")),
        ),
        ("GET", "/api/v1/recall?q=marker&k=5", None),
        ("GET", "/api/v1/recall?q=drm50&k=5", None),
        ("GET", "/api/v1/health", None),
        ("GET", "/api/v1/health", None),
        ("POST", "/api/v1/dream", None),
        ("GET", "/api/v1/observability/salience", None),
    ];
    let barrier = Arc::new(tokio::sync::Barrier::new(requests.len()));

    let tasks: Vec<_> = requests
        .into_iter()
        .map(|(method, uri, body)| {
            let router = router.clone();
            let barrier = Arc::clone(&barrier);
            let root = canonical_b.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                let (status, text) = request_for(&router, method, uri, &root, body).await;
                (method, uri, status, text)
            })
        })
        .collect();
    let mut failures = Vec::new();
    for task in tasks {
        let (method, uri, status, text) = task.await.expect("request task");
        if !status.is_success() {
            failures.push((method, uri, status, text));
        }
    }

    assert!(
        failures.is_empty(),
        "every concurrent first request to B must succeed; failures (method, uri, status, \
         body): {failures:#?}"
    );
    assert_eq!(state.runtimes.lock().unwrap().len(), 1);
}

/// Pins DRM-50's wait: while this daemon's own `watch` still holds B's writer
/// lock, as a runtime it released does until its tasks end, a learn for B
/// waits for the lock and gets 201 instead of 500.
#[tokio::test]
async fn learn_waits_while_the_daemons_own_lock_is_released() {
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state();
    let router = build_router(state);
    let held = writer_lock(&AgentRoot::new(canonical_b.clone()));
    let release = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(held);
    });

    let (status, body) = learn_for(&router, &canonical_b, "waited marker drm50").await;

    assert_eq!(
        status,
        StatusCode::CREATED,
        "a learn for B must wait out the daemon's own lock; body: {body}"
    );
    release.await.expect("release task");
}

/// Pins DRM-50's bound: when this daemon's own `watch` keeps B's writer lock,
/// a learn for B waits for at most the bound and then gets today's 500, which
/// names the daemon's own pid.
#[tokio::test]
async fn learn_gives_up_on_the_daemons_own_lock_after_the_bound() {
    use std::time::{Duration, Instant};

    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state();
    let router = build_router(state);
    let _held = writer_lock(&AgentRoot::new(canonical_b.clone()));

    let started = Instant::now();
    let (status, body) = tokio::time::timeout(
        Duration::from_secs(10),
        learn_for(&router, &canonical_b, "bounded marker drm50"),
    )
    .await
    .expect("the wait on the daemon's own lock must be bounded");
    let waited = started.elapsed();

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body: {body}");
    let expected = format!(
        "project writer lock is held by pid {} (watch)",
        std::process::id()
    );
    assert!(
        body.contains(&expected),
        "the 500 must name the daemon's own lock; body: {body}"
    );
    // `OWN_LOCK_WAIT` is 2 s; the 100 ms margin is for timer granularity.
    assert!(
        waited >= Duration::from_millis(1_900),
        "the request must wait out the bound; waited {waited:?}"
    );
}

/// Pins DRM-50's rule that only this process's own `watch` is waited for: a
/// writer lock held by another process is a real second writer, so a learn is
/// refused at once with that holder's pid, as before.
#[tokio::test]
async fn learn_is_refused_at_once_when_another_process_holds_the_lock() {
    use std::io::Write;
    use std::time::{Duration, Instant};

    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state();
    let router = build_router(state);
    let dreamd_dir = AgentRoot::new(canonical_b.clone()).dreamd_dir();
    std::fs::create_dir_all(&dreamd_dir).unwrap();
    let other = std::process::id().wrapping_add(1);
    let mut lockfile = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(dreamd_dir.join(crate::writer_lock::WRITER_LOCK_FILENAME))
        .unwrap();
    lockfile
        .try_lock()
        .expect("hold B's writer lock as another process would");
    writeln!(lockfile, r#"{{"pid":{other},"kind":"watch"}}"#).unwrap();

    let started = Instant::now();
    let (status, body) = learn_for(&router, &canonical_b, "refused marker drm50").await;
    let took = started.elapsed();

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body: {body}");
    let expected = format!("project writer lock is held by pid {other} (watch)");
    assert!(
        body.contains(&expected),
        "the 500 must name the other process; body: {body}"
    );
    assert!(
        took < Duration::from_secs(1),
        "another process's lock must be refused at once; took {took:?}"
    );
}

/// Pins DRM-50's per-root gate: a learn waiting on B's writer lock holds only
/// B's gate, so a request for another root C is answered at once. C has no
/// `.agent/`, so its open fails straight away instead of opening an index.
#[tokio::test]
async fn a_wait_on_one_projects_lock_does_not_hold_up_another() {
    use std::time::{Duration, Instant};

    let (_dir_a, _dir_b, canonical_a, canonical_b, state) = make_routing_state();
    let dir_c = tempfile::tempdir().unwrap();
    let canonical_c = std::fs::canonicalize(dir_c.path()).unwrap();
    let registry = [&canonical_a, &canonical_b, &canonical_c]
        .iter()
        .map(|root| format!("[[projects]]\nroot = \"{}\"\n", root.to_string_lossy()))
        .collect::<String>();
    std::fs::write(&state.registry_path, registry).unwrap();
    let router = build_router(state);
    let _held = writer_lock(&AgentRoot::new(canonical_b.clone()));

    let waiting = {
        let router = router.clone();
        let root = canonical_b.clone();
        tokio::spawn(async move {
            tokio::time::timeout(
                Duration::from_secs(10),
                learn_for(&router, &root, "waiting marker drm50"),
            )
            .await
        })
    };
    // Let B's learn reach its wait.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let started = Instant::now();
    let (status, body) = learn_for(&router, &canonical_c, "other root marker drm50").await;
    let took = started.elapsed();

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body: {body}");
    assert!(
        body.contains("no .agent/ store"),
        "C's learn must fail on its missing store; body: {body}"
    );
    assert!(
        took < Duration::from_secs(1),
        "C's learn must not wait behind B's; took {took:?}"
    );
    let (status, body) = waiting
        .await
        .expect("B's learn task")
        .expect("B's wait must be bounded");
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body: {body}");
}

/// A `POST /learn` for project B appends to B's JSONL, leaves the boot
/// project A's JSONL untouched, and recall(B) surfaces it (WEG-272). A
/// dispatch to the boot coordinator regardless of `entry.root` would misfile
/// B's learning into A's JSONL.
#[tokio::test]
async fn learn_routes_to_owning_project_not_boot() {
    use crate::server::tantivy_handle::IndexerMsg;

    let (_dir_a, _dir_b, canonical_a, canonical_b, state) = make_routing_state();
    let router = build_router(state.clone());

    const MARKER: &str = "routed distinctive marker for project bee";
    let body = sample_body("rust::routing", MARKER);
    let resp = router
        .into_service()
        .oneshot(with_peer_uid(
            Request::builder()
                .method("POST")
                .uri("/api/v1/learn")
                .agent_root(canonical_b.to_str().unwrap())
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CREATED,
        "append to B must succeed"
    );

    // (1) The record landed in B's JSONL.
    let b_jsonl = std::fs::read_to_string(AgentRoot::new(canonical_b.clone()).episodic_jsonl())
        .expect("B's JSONL must exist after a routed append");
    assert!(
        b_jsonl.contains(MARKER),
        "B's JSONL must contain the routed learning; got: {b_jsonl:?}"
    );

    // (2) Project A's JSONL is untouched — this is the misfiling bug's tell.
    let a_jsonl = std::fs::read_to_string(AgentRoot::new(canonical_a.clone()).episodic_jsonl())
        .unwrap_or_default();
    assert!(
        !a_jsonl.contains(MARKER),
        "the boot project A's JSONL must not contain B's learning; got: {a_jsonl:?}"
    );

    // (3) recall(B) surfaces it. The coordinator forwarded IndexerMsg::Append
    // before the 201, so a Flush on B's indexer is FIFO-ordered after it;
    // flush + reload makes the assertion deterministic (no cadence wait).
    let b_sender = state
        .with_index_handle(&canonical_b, |h| h.sender())
        .await
        .expect("resolve B index sender");
    let (ack_tx, ack_rx) = oneshot::channel();
    b_sender
        .send(IndexerMsg::Flush { ack: ack_tx })
        .await
        .expect("send flush to B indexer");
    ack_rx.await.expect("flush ack").expect("flush ok");

    let b_reader = state
        .with_index_handle(&canonical_b, |h| h.reader().clone())
        .await
        .expect("resolve B reader");
    b_reader.reload().expect("reload B reader to latest commit");

    let (_, schema_fields) = crate::index::build_schema();
    let now_sec = chrono::Utc::now().timestamp();
    let results = crate::recall(&b_reader, &schema_fields, MARKER, 5, now_sec).expect("recall B");
    assert!(
        results
            .iter()
            .any(|r| r.content.contains("distinctive marker")),
        "recall(B) must return the routed learning; got {} results",
        results.len()
    );
}

/// A `POST /learn` for the pinned boot project A still routes to the boot
/// coordinator (`state.supervisor`) and lands in A's JSONL — and must not
/// open a `runtimes` entry: the boot project has exactly one coordinator.
#[tokio::test]
async fn learn_to_boot_root_uses_primary_supervisor() {
    let (_dir_a, _dir_b, canonical_a, _canonical_b, state) = make_routing_state();
    let router = build_router(state.clone());

    const MARKER: &str = "boot project alpha learning marker";
    let body = sample_body("rust::boot", MARKER);
    let resp = router
        .into_service()
        .oneshot(with_peer_uid(
            Request::builder()
                .method("POST")
                .uri("/api/v1/learn")
                .agent_root(canonical_a.to_str().unwrap())
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let a_jsonl = std::fs::read_to_string(AgentRoot::new(canonical_a.clone()).episodic_jsonl())
        .expect("A's JSONL must exist");
    assert!(
        a_jsonl.contains(MARKER),
        "boot append must land in A's JSONL"
    );

    // The boot project uses state.supervisor — routing must not create a
    // per-root coordinator for it.
    assert_eq!(
        state.runtimes.lock().unwrap().len(),
        0,
        "boot-project routing must not populate runtimes"
    );
}

/// Idempotency is per-coordinator (each owns its own LRU keyed by its
/// canonical root), so the same dedup key sent to A and to B yields two
/// distinct records — no cross-project collision — while a retry of the
/// same learning on B is still deduplicated within B.
#[tokio::test]
async fn dedup_key_does_not_collide_across_projects() {
    let (_dir_a, _dir_b, canonical_a, canonical_b, state) = make_routing_state();
    let router = build_router(state);

    async fn post_with_key(
        router: &axum::Router,
        root: &str,
        key: &str,
        content: &str,
    ) -> serde_json::Value {
        let body = serde_json::json!({
            "schema_version": "1.0.0",
            "id": format!("evt_{SAMPLE_ULID}"),
            "timestamp": "2026-05-20T12:00:00Z",
            "pain": 5.0,
            "importance": 5.0,
            "skill_action": "rust::dedup",
            "source_harness": "test-harness",
            "content": content
        });
        let resp = router
            .clone()
            .into_service()
            .oneshot(with_peer_uid(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/learn")
                    .agent_root(root)
                    .header("content-type", "application/json")
                    .header("x-client-dedup-key", key)
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        body_json(resp).await
    }

    let a = post_with_key(
        &router,
        canonical_a.to_str().unwrap(),
        "shared-key",
        "shared content",
    )
    .await;
    let b = post_with_key(
        &router,
        canonical_b.to_str().unwrap(),
        "shared-key",
        "shared content",
    )
    .await;
    let b2 = post_with_key(
        &router,
        canonical_b.to_str().unwrap(),
        "shared-key",
        "shared content",
    )
    .await;

    assert_ne!(
        a["id"], b["id"],
        "same dedup key on different projects must not collide (per-coordinator LRU)"
    );
    assert_eq!(a["deduplicated"], false, "first A append is fresh");
    assert_eq!(b["deduplicated"], false, "first B append is fresh");
    assert_eq!(b["id"], b2["id"], "repeat on B must dedup within B");
    assert_eq!(
        b2["deduplicated"], true,
        "second B append is flagged deduplicated"
    );
}

// ── bearer_auth_middleware, the off-Unix auth layer (AILAB-192) ──────────────

/// The token `auth.json` holds for most of these tests.
const BEARER_TOKEN_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A *different* valid token, for the rotation proof. Differs from
/// `BEARER_TOKEN_A` in every nibble, so nothing about the comparison can pass
/// it by accident.
const BEARER_TOKEN_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

/// Write the AILAB-203 `~/.agent/auth.json` wire shape: `{"token":"<64 hex>"}`.
/// `std::fs::write`. These fixtures live in a tempdir and are not the daemon's
/// durable replace.
fn write_auth_json(path: &std::path::Path, token_hex: &str) {
    std::fs::write(path, format!("{{\"token\":\"{token_hex}\"}}\n")).unwrap();
}

/// `Authorization: Bearer <hex>`.
fn bearer_header(scheme_and_credential: &str) -> axum::http::HeaderValue {
    axum::http::HeaderValue::from_str(scheme_and_credential).unwrap()
}

/// A one-route router behind `bearer_auth_middleware`, mounted exactly the way
/// `build_router` mounts it off Unix: outermost, stated with the `auth.json`
/// path alone rather than the whole `AppState`.
///
/// Deliberately **not** `build_router`. Linux is a unix target — which is where
/// every AILAB-192 proof runs — so `build_router` here mounts
/// `peer_uid_middleware` and no bearer layer at all;
/// `unix_router_has_no_bearer_layer` below pins precisely that. The middleware
/// is `cfg`-free so it can be driven on its own from a unix test, which is the
/// whole reason it was written `cfg`-free.
fn bearer_router(auth_json: Option<PathBuf>) -> axum::Router {
    axum::Router::new()
        .route("/ping", axum::routing::get(|| async { StatusCode::OK }))
        .layer(axum::middleware::from_fn_with_state(
            auth_json,
            bearer_auth_middleware,
        ))
}

/// `GET /ping` through `router`, with `authorization` set if given. Returns the
/// status and the parsed body so the "every rejection looks identical" property
/// is assertable, not just the status.
async fn bearer_ping(
    router: &axum::Router,
    authorization: Option<axum::http::HeaderValue>,
) -> (StatusCode, serde_json::Value) {
    let mut builder = Request::builder().method("GET").uri("/ping");
    if let Some(value) = authorization {
        builder = builder.header(axum::http::header::AUTHORIZATION, value);
    }
    let resp = router
        .clone()
        .into_service()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    // A 200 from the `/ping` handler has an empty body; only the 401s carry
    // JSON, and only they are ever inspected.
    if status == StatusCode::OK {
        return (status, serde_json::Value::Null);
    }
    (status, body_json(resp).await)
}

/// AILAB-192: no `Authorization` header → 401. Not 403 — 403 is the
/// peer-UID verdict and this layer can never reach it.
#[tokio::test]
async fn bearer_missing_authorization_is_401() {
    let dir = tempfile::tempdir().unwrap();
    let auth_json = dir.path().join("auth.json");
    write_auth_json(&auth_json, BEARER_TOKEN_A);
    let router = bearer_router(Some(auth_json));

    let (status, _) = bearer_ping(&router, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_ne!(
        status,
        StatusCode::FORBIDDEN,
        "403 is peer-UID's verdict; the bearer layer must never issue it"
    );
}

/// AILAB-192: a well-formed `Bearer` header carrying the wrong 64-hex
/// token → 401.
#[tokio::test]
async fn bearer_wrong_token_is_401() {
    let dir = tempfile::tempdir().unwrap();
    let auth_json = dir.path().join("auth.json");
    write_auth_json(&auth_json, BEARER_TOKEN_A);
    let router = bearer_router(Some(auth_json));

    let (status, _) = bearer_ping(
        &router,
        Some(bearer_header(&format!("Bearer {BEARER_TOKEN_B}"))),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// AILAB-192: the right token reaches the handler — the auth layer letting a
/// request through, deliberately on a bare `/ping` and not on
/// `GET /api/v1/health`, which is behind `agent_root_middleware` and opens the
/// project (BZR-1243).
#[tokio::test]
async fn bearer_right_token_is_200() {
    let dir = tempfile::tempdir().unwrap();
    let auth_json = dir.path().join("auth.json");
    write_auth_json(&auth_json, BEARER_TOKEN_A);
    let router = bearer_router(Some(auth_json));

    let (status, _) = bearer_ping(
        &router,
        Some(bearer_header(&format!("Bearer {BEARER_TOKEN_A}"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

/// AILAB-192: the per-request re-read proof, and the reason
/// `read_auth_token` is called in the middleware body with no cache, no
/// `OnceCell` and no memoized `AuthToken` anywhere on the path.
///
/// One router instance, one middleware layer, one state — only the file on disk
/// changes between the two requests. A token resolved once at mount time (or
/// memoized on first use) would keep honoring `BEARER_TOKEN_A` here and the
/// second request would still be 200, which is exactly the bug: a
/// `dreamd service install --force` rotation would not take effect until the
/// daemon restarted, leaving a revoked credential working.
#[tokio::test]
async fn bearer_rewritten_auth_json_401s_the_next_request() {
    let dir = tempfile::tempdir().unwrap();
    let auth_json = dir.path().join("auth.json");
    write_auth_json(&auth_json, BEARER_TOKEN_A);
    let router = bearer_router(Some(auth_json.clone()));
    let header = bearer_header(&format!("Bearer {BEARER_TOKEN_A}"));

    let (before, _) = bearer_ping(&router, Some(header.clone())).await;
    assert_eq!(
        before,
        StatusCode::OK,
        "token A is live before the rotation"
    );

    // The `--force` rotation, as far as the running daemon can observe it.
    write_auth_json(&auth_json, BEARER_TOKEN_B);

    let (after, _) = bearer_ping(&router, Some(header)).await;
    assert_eq!(
        after,
        StatusCode::UNAUTHORIZED,
        "the same router instance must re-read auth.json and reject the rotated-out token"
    );

    // And the new token works through that same instance, so the rejection
    // above is a re-read and not the layer having simply broken.
    let (rotated, _) = bearer_ping(
        &router,
        Some(bearer_header(&format!("Bearer {BEARER_TOKEN_B}"))),
    )
    .await;
    assert_eq!(rotated, StatusCode::OK, "the rotated-in token is accepted");
}

/// AILAB-192: `auth.json` does not exist yet (nothing has run
/// `dreamd service install`) → 401, with a body byte-identical to the
/// wrong-token 401. Distinguishable answers here would be a probe oracle
/// reporting the daemon's install state to an unauthenticated caller.
#[tokio::test]
async fn bearer_absent_auth_file_is_401() {
    let dir = tempfile::tempdir().unwrap();
    let absent = dir.path().join("auth.json");
    assert!(!absent.exists(), "fixture must start with no token file");
    let no_file_router = bearer_router(Some(absent));

    let (status, no_file_body) = bearer_ping(
        &no_file_router,
        Some(bearer_header(&format!("Bearer {BEARER_TOKEN_A}"))),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Same request shape against a router whose file exists and holds a
    // *different* token.
    let present = dir.path().join("present.json");
    write_auth_json(&present, BEARER_TOKEN_B);
    let (mismatch_status, mismatch_body) = bearer_ping(
        &bearer_router(Some(present)),
        Some(bearer_header(&format!("Bearer {BEARER_TOKEN_A}"))),
    )
    .await;

    assert_eq!(mismatch_status, status, "same status for both failures");
    assert_eq!(
        no_file_body, mismatch_body,
        "\"no token file yet\" and \"wrong token\" must be indistinguishable"
    );
}

/// AILAB-192: `auth_json` is `None` → 401 on every request, fail-closed.
/// A router built without a token path has no way to authenticate anyone, so it
/// authenticates no one; reading `None` as "no auth required" would turn a
/// forgotten `with_auth_json` call into an open daemon.
#[tokio::test]
async fn bearer_none_auth_path_is_401() {
    let router = bearer_router(None);

    for authorization in [
        None,
        Some(bearer_header(&format!("Bearer {BEARER_TOKEN_A}"))),
        Some(bearer_header(&format!("Bearer {BEARER_TOKEN_B}"))),
    ] {
        let (status, _) = bearer_ping(&router, authorization).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "a router with no auth.json path must never serve a request"
        );
    }
}

/// AILAB-192: the scheme grammar. Only `bearer <non-empty credential>`,
/// ASCII-case-insensitively and with exactly one space, is even considered — a
/// correct credential presented under any other shape is still 401.
#[tokio::test]
async fn bearer_malformed_scheme_is_401() {
    let dir = tempfile::tempdir().unwrap();
    let auth_json = dir.path().join("auth.json");
    write_auth_json(&auth_json, BEARER_TOKEN_A);
    let router = bearer_router(Some(auth_json));

    // Every one of these carries the *correct* token, so a 200 could only come
    // from the header parser being too permissive.
    for raw in [
        format!("Basic {BEARER_TOKEN_A}"),
        BEARER_TOKEN_A.to_string(),
        "Bearer".to_string(),
        "Bearer ".to_string(),
        format!("Bearer  {BEARER_TOKEN_A}"),
        format!("Bearer\t{BEARER_TOKEN_A}"),
    ] {
        let (status, _) = bearer_ping(&router, Some(bearer_header(&raw))).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "malformed Authorization {raw:?} must be 401"
        );
    }

    // A non-ASCII header value. `HeaderValue::from_bytes` accepts obs-text
    // (0x80..=0xFF), so this is a value a real client can put on the wire;
    // `HeaderValue::to_str` refuses it, and that refusal must be a 401 rather
    // than a panic or a 500.
    let non_ascii = axum::http::HeaderValue::from_bytes(b"Bearer \xff\xfe").unwrap();
    let (status, _) = bearer_ping(&router, Some(non_ascii)).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a non-ASCII Authorization value must be 401"
    );
}

/// AILAB-192: the scheme match is ASCII-case-insensitive, so a client that
/// sends `bearer` (RFC 7235 makes the scheme token case-insensitive, and HTTP
/// clients differ) is accepted with the right credential.
#[tokio::test]
async fn bearer_lowercase_scheme_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let auth_json = dir.path().join("auth.json");
    write_auth_json(&auth_json, BEARER_TOKEN_A);
    let router = bearer_router(Some(auth_json));

    for scheme in ["bearer", "Bearer", "BEARER", "BeArEr"] {
        let (status, _) = bearer_ping(
            &router,
            Some(bearer_header(&format!("{scheme} {BEARER_TOKEN_A}"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "scheme {scheme:?} must be accepted");
    }
}

/// AILAB-192: the Unix router's outermost layer is still the peer-UID one
/// and **no** bearer layer leaked onto this target.
///
/// A real `build_router(state)` request with neither an `Authorization` header
/// nor a `PeerUid` extension is the one probe that separates the two: the
/// bearer layer would answer 401 (it sees no credential), the peer-UID layer
/// answers 403 (it sees no extension). 403 therefore pins both facts at once —
/// peer-UID is outermost, and the `#[cfg(not(unix))]` bearer arm is genuinely
/// absent here rather than merely mounted further in.
#[tokio::test]
async fn unix_router_has_no_bearer_layer() {
    let dir = tempfile::tempdir().unwrap();
    let state = make_test_state(dir.path().join("registry.toml"));
    let router = build_router(state);

    let resp = router
        .into_service()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/recall?q=test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "the Unix router's outermost layer must be peer_uid_middleware"
    );
    assert_ne!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "a 401 here would mean the bearer layer is mounted on Unix"
    );
}

// ── POST /api/v1/migrate stub (BZR-187) ──────────────────────────────────────

#[tokio::test]
async fn migrate_without_peer_uid_is_403() {
    let (_dir, root_str, router) = mock_router_with_dir();

    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/migrate")
        .agent_root(&root_str)
        .body(Body::empty())
        .unwrap();

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let json = body_json(resp).await;
    let error = json["error"].as_str().expect("error field");
    assert!(
        !error.contains("no schema migration available"),
        "auth must reject before the stub handler runs: {error}"
    );
}

#[tokio::test]
async fn migrate_missing_agent_root_is_400() {
    let (_dir, router) = test_router();

    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/migrate")
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn migrate_unregistered_root_is_404() {
    let (dir, router) = test_router();

    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/migrate")
            .agent_root(dir.path().to_str().unwrap())
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn migrate_registered_root_is_501() {
    let (_dir, root_str, router) = mock_router_with_dir();

    let req = with_peer_uid(
        Request::builder()
            .method("POST")
            .uri("/api/v1/migrate")
            .agent_root(&root_str)
            .body(Body::empty())
            .unwrap(),
    );

    let resp = router.into_service().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
    let json = body_json(resp).await;
    assert_eq!(json["error"], "no schema migration available");
    assert_eq!(
        json["current_schema_version"],
        dreamd_protocol::RECORD_SCHEMA_VERSION
    );
}

// ── /health reads the live marks (BZR-1243) ──────────────────────────────────

/// `POST /api/v1/learn` to `root`; returns the minted id.
async fn post_learn(router: &axum::Router, root: &str, content: &str) -> String {
    let body = sample_body("rust::health", content);
    let resp = router
        .clone()
        .into_service()
        .oneshot(with_peer_uid(
            Request::builder()
                .method("POST")
                .uri("/api/v1/learn")
                .agent_root(root)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    body_json(resp).await["id"].as_str().unwrap().to_owned()
}

/// `GET /api/v1/health` for `root`: the status and the body.
async fn health_of(router: &axum::Router, root: &str) -> (StatusCode, serde_json::Value) {
    let resp = router
        .clone()
        .into_service()
        .oneshot(with_peer_uid(
            Request::builder()
                .method("GET")
                .uri("/api/v1/health")
                .agent_root(root)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    let status = resp.status();
    (status, body_json(resp).await)
}

/// The `index` object `/health` returns for these values.
fn health_index(
    stale: bool,
    tail: Option<&str>,
    last_indexed: Option<&str>,
    unindexed: usize,
) -> serde_json::Value {
    serde_json::json!({
        "stale": stale,
        "jsonl_tail_id": tail,
        "last_indexed_id": last_indexed,
        "unindexed_count": unindexed,
    })
}

fn primary_of(state: &AppState) -> Arc<crate::server::TantivyIndexHandle> {
    Arc::clone(&state.primary.as_ref().expect("a primary handle").1)
}

#[tokio::test]
async fn health_reads_live_marks_not_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root = dir.path().to_str().unwrap().to_owned();
    write_registry(&registry_path, &root);
    let state = make_real_state(dir.path(), registry_path);
    let router = build_router(state.clone());

    post_learn(&router, &root, "first health learning").await;
    let second = post_learn(&router, &root, "second health learning").await;
    primary_of(&state).flush().await.expect("flush");

    // A directory where the log goes: anything that reads the log fails.
    let jsonl = AgentRoot::new(dir.path()).episodic_jsonl();
    std::fs::rename(&jsonl, jsonl.with_extension("aside")).unwrap();
    std::fs::create_dir(&jsonl).unwrap();

    let (status, json) = health_of(&router, &root).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(
        json["index"],
        health_index(false, Some(&second), Some(&second), 0)
    );
}

#[tokio::test]
async fn health_counts_appends_the_indexer_has_not_committed() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root = dir.path().to_str().unwrap().to_owned();
    write_registry(&registry_path, &root);
    // The cadence never fires during the test: `flush` is the only commit.
    let state = make_real_state_with_cadence(
        dir.path(),
        registry_path,
        std::time::Duration::from_secs(3600),
    );
    let router = build_router(state.clone());

    post_learn(&router, &root, "one").await;
    post_learn(&router, &root, "two").await;
    let third = post_learn(&router, &root, "three").await;

    let (status, json) = health_of(&router, &root).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["index"], health_index(true, Some(&third), None, 3));

    primary_of(&state).flush().await.expect("flush");

    let (status, json) = health_of(&router, &root).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(
        json["index"],
        health_index(false, Some(&third), Some(&third), 0)
    );
}

#[tokio::test]
async fn health_matches_the_disk_check_when_quiescent() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root = dir.path().to_str().unwrap().to_owned();
    write_registry(&registry_path, &root);
    let state = make_real_state(dir.path(), registry_path);
    let router = build_router(state.clone());

    post_learn(&router, &root, "quiescent one").await;
    post_learn(&router, &root, "quiescent two").await;
    primary_of(&state).flush().await.expect("flush");

    let (status, json) = health_of(&router, &root).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let disk =
        crate::server::assess_index_freshness(&AgentRoot::new(dir.path())).expect("assess on disk");
    assert_eq!(json["index"], serde_json::to_value(disk).unwrap());
}

#[tokio::test]
async fn health_of_a_second_project_reads_its_own_runtime() {
    let (_dir_a, _dir_b, canonical_a, canonical_b, state) = make_routing_state();
    let router = build_router(state.clone());
    let (root_a, root_b) = (
        canonical_a.to_str().unwrap().to_owned(),
        canonical_b.to_str().unwrap().to_owned(),
    );

    post_learn(&router, &root_b, "bee one").await;
    let second_b = post_learn(&router, &root_b, "bee two").await;
    let (ack_tx, ack_rx) = oneshot::channel();
    state
        .with_index_handle(&canonical_b, |h| h.sender())
        .await
        .expect("B's index")
        .send(crate::server::IndexerMsg::Flush { ack: ack_tx })
        .await
        .expect("send flush to B");
    ack_rx.await.expect("flush ack").expect("flush ok");

    let (status, json) = health_of(&router, &root_b).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(
        json["index"],
        health_index(false, Some(&second_b), Some(&second_b), 0)
    );

    let (status, json) = health_of(&router, &root_a).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["index"], health_index(false, None, None, 0));
}

#[tokio::test]
async fn health_opens_a_cold_project_like_recall() {
    let (_dir_a, _dir_b, canonical_a, canonical_b, state) = make_routing_state();
    // A third registered root with no `.agent/`.
    let dir_c = tempfile::tempdir().unwrap();
    let canonical_c = std::fs::canonicalize(dir_c.path()).unwrap();
    std::fs::write(
        &state.registry_path,
        format!(
            "[[projects]]\nroot = \"{}\"\n[[projects]]\nroot = \"{}\"\n[[projects]]\nroot = \"{}\"\n",
            canonical_a.to_string_lossy(),
            canonical_b.to_string_lossy(),
            canonical_c.to_string_lossy(),
        ),
    )
    .unwrap();
    // B's store holds two records and has no live runtime.
    let agent_root_b = AgentRoot::new(canonical_b.clone());
    std::fs::create_dir_all(agent_root_b.episodic_dir()).unwrap();
    let ids = [
        "evt_01ARZ3NDEKTSV4RRFFQ69G5FA0",
        "evt_01ARZ3NDEKTSV4RRFFQ69G5FA1",
    ];
    let mut log = String::new();
    for id in ids {
        let learning = AgentLearning {
            id: EventId::parse(id).unwrap(),
            ..placeholder_learning("rust::cold")
        };
        log.push_str(&serde_json::to_string(&learning).unwrap());
        log.push('\n');
    }
    std::fs::write(agent_root_b.episodic_jsonl(), log).unwrap();
    assert!(
        state
            .runtimes
            .lock()
            .unwrap()
            .get_mut(&canonical_b)
            .is_none(),
        "precondition: B is not loaded"
    );
    let router = build_router(state.clone());

    let (status, json) = health_of(&router, canonical_b.to_str().unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(
        json["index"],
        health_index(false, Some(ids[1]), Some(ids[1]), 0)
    );
    assert!(
        state
            .runtimes
            .lock()
            .unwrap()
            .get_mut(&canonical_b)
            .is_some(),
        "health opened B's runtime"
    );

    let (status, json) = health_of(&router, canonical_c.to_str().unwrap()).await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "a registered root without `.agent/`: {json}"
    );
}

// ── BZR-1437: recall commits the appends acked before it ─────────────────────

/// `GET /api/v1/recall` right after `POST /api/v1/learn` finds the learning.
/// The primary index commits only every hour, so only a commit before the
/// recall can make it visible.
#[tokio::test]
async fn recall_sees_a_learn_acked_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root = dir.path().to_str().unwrap().to_owned();
    write_registry(&registry_path, &root);
    let state = make_real_state_with_cadence(
        dir.path(),
        registry_path,
        std::time::Duration::from_secs(3600),
    );
    let router = build_router(state.clone());

    let id = post_learn(&router, &root, "bzr1437 quillwhisk router").await;
    let resp = router
        .clone()
        .into_service()
        .oneshot(with_peer_uid(
            Request::builder()
                .method("GET")
                .uri("/api/v1/recall?q=quillwhisk&k=5")
                .agent_root(&root)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    let hits = json["results"].as_array().expect("results array");
    assert!(
        hits.iter()
            .any(|r| r["content"] == "bzr1437 quillwhisk router"),
        "the first recall must find the learning: {json}"
    );
    assert_eq!(
        primary_of(&state)
            .commit_mark()
            .last_indexed_id
            .map(|i| i.as_str().to_owned()),
        Some(id),
        "the recall committed the learning"
    );
}

/// `GET /api/v1/recall` for `q` on `root`: the status and the body.
async fn recall_of(router: &axum::Router, root: &str, q: &str) -> (StatusCode, serde_json::Value) {
    let resp = router
        .clone()
        .into_service()
        .oneshot(with_peer_uid(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/recall?q={q}&k=5"))
                .agent_root(root)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    let status = resp.status();
    (status, body_json(resp).await)
}

/// DRM-109 test 3: a `k` over the limit is a 400 with the shared message,
/// before any search; at the limit every match comes back, and `k=0` returns
/// none. `k=101` goes first, so the base fails before the huge value.
#[tokio::test]
async fn recall_refuses_k_over_100() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root = dir.path().to_str().unwrap().to_owned();
    write_registry(&registry_path, &root);
    let state = make_real_state_with_cadence(
        dir.path(),
        registry_path,
        std::time::Duration::from_secs(3600),
    );
    let router = build_router(state);
    for content in ["drm109 one", "drm109 two", "drm109 three"] {
        post_learn(&router, &root, content).await;
    }

    let recall_k = |k: &'static str| {
        let router = router.clone();
        let root = root.clone();
        async move {
            let resp = router
                .into_service()
                .oneshot(with_peer_uid(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/api/v1/recall?q=drm109&k={k}"))
                        .agent_root(&root)
                        .body(Body::empty())
                        .unwrap(),
                ))
                .await
                .unwrap();
            let status = resp.status();
            (status, body_json(resp).await)
        }
    };

    for k in ["101", "4294967295"] {
        let (status, json) = recall_k(k).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "k={k}: {json}");
        assert_eq!(
            json,
            serde_json::json!({ "error": "k must be at most 100" }),
            "k={k}"
        );
    }

    let (status, json) = recall_k("100").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["results"].as_array().map(Vec::len), Some(3), "{json}");

    let (status, json) = recall_k("0").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["results"], serde_json::json!([]), "{json}");
}

/// BZR-1468 test 7: the `GET /api/v1/recall` hit for a learning carries the
/// id `POST /api/v1/learn` returned.
#[tokio::test]
async fn recall_hit_carries_the_learned_id() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root = dir.path().to_str().unwrap().to_owned();
    write_registry(&registry_path, &root);
    let state = make_real_state_with_cadence(
        dir.path(),
        registry_path,
        std::time::Duration::from_secs(3600),
    );
    let router = build_router(state);

    let content = "bzr1468 snorkelwisp router";
    let id = post_learn(&router, &root, content).await;
    let (status, json) = recall_of(&router, &root, "snorkelwisp").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let hit = json["results"]
        .as_array()
        .expect("results array")
        .iter()
        .find(|r| r["content"] == content)
        .unwrap_or_else(|| panic!("the recall must find the learning: {json}"));
    assert_eq!(
        hit.get("id"),
        Some(&serde_json::Value::String(id)),
        "the hit must carry the learned id: {json}"
    );
}

/// The content of every hit in a recall body.
fn hit_contents(json: &serde_json::Value) -> Vec<String> {
    json["results"]
        .as_array()
        .expect("results array")
        .iter()
        .map(|r| r["content"].as_str().unwrap_or("").to_owned())
        .collect()
}

/// R1 in the daemon: a recall with nothing pending sends the indexer no
/// commit request. It reads the booted project's coordinator's append count.
#[tokio::test]
async fn recalls_with_nothing_pending_send_no_commit_request() {
    use std::sync::atomic::Ordering::SeqCst;

    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root = dir.path().to_str().unwrap().to_owned();
    write_registry(&registry_path, &root);
    let state = make_real_state_with_cadence(
        dir.path(),
        registry_path,
        std::time::Duration::from_secs(3600),
    );
    let router = build_router(state.clone());
    let primary = primary_of(&state);
    let flushes = || primary.counts().flush_requests.load(SeqCst);

    for _ in 0..3 {
        let (status, _) = recall_of(&router, &root, "nothingyet").await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(flushes(), 0, "no learn yet: no commit request");

    post_learn(&router, &root, "bzr1437 daemonpending").await;
    recall_of(&router, &root, "daemonpending").await;
    assert_eq!(flushes(), 1, "the first recall after a learn asks once");
    for _ in 0..3 {
        recall_of(&router, &root, "daemonpending").await;
    }
    assert_eq!(flushes(), 1, "the learn is committed: no further request");
}

/// R2 in the daemon: when the indexer does not commit within the recall wait,
/// `GET /api/v1/recall` answers `200` from the last commit.
#[tokio::test]
async fn recall_answers_from_the_last_commit_when_the_indexer_stalls() {
    use crate::server::indexer_actor::FLUSH_STALL;
    use crate::server::tantivy_handle::RECALL_FLUSH_TIMEOUT;

    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.toml");
    let root = dir.path().to_str().unwrap().to_owned();
    write_registry(&registry_path, &root);
    let state = make_real_state_with_cadence(
        dir.path(),
        registry_path,
        std::time::Duration::from_secs(3600),
    );
    let router = build_router(state.clone());

    post_learn(&router, &root, "bzr1437 daemonstall alpha").await;
    let (_, json) = recall_of(&router, &root, "daemonstall").await;
    assert!(
        hit_contents(&json).iter().any(|c| c.ends_with("alpha")),
        "the first recall commits alpha: {json}"
    );

    let stall = AgentRoot::new(dir.path())
        .dreamd_dir()
        .join("failpoint-flush-stall");
    std::fs::write(&stall, b"").unwrap();
    post_learn(&router, &root, "bzr1437 daemonstall beta").await;
    let started = std::time::Instant::now();
    let (status, json) = recall_of(&router, &root, "daemonstall").await;
    let waited = started.elapsed();
    std::fs::remove_file(&stall).unwrap();

    assert_eq!(
        status,
        StatusCode::OK,
        "a timed-out wait is not an error: {json}"
    );
    assert!(
        waited >= RECALL_FLUSH_TIMEOUT,
        "the recall waits: {waited:?}"
    );
    assert!(
        waited < FLUSH_STALL,
        "the recall must not wait out the stall: {waited:?}"
    );
    let hits = hit_contents(&json);
    assert!(hits.iter().any(|c| c.ends_with("alpha")), "{json}");
    assert!(!hits.iter().any(|c| c.ends_with("beta")), "{json}");
}

// ── DRM-51 / DRM-95: a replaced store is reopened on the next request ───────

/// Recall `q` for `root` until a hit's content has it: at most 50 tries,
/// 100 ms apart. Once found, the append is committed. The indexer can still be
/// writing its ledger edges, or have a resync to run; `seed_then_clean` waits
/// for both before it deletes `.dreamd/`.
async fn recall_until_found(router: &axum::Router, root: &std::path::Path, q: &str) {
    let uri = format!("/api/v1/recall?q={q}&k=5");
    let mut last = (StatusCode::OK, String::new());
    for _ in 0..50 {
        last = request_for(router, "GET", &uri, root, None).await;
        if last.0 == StatusCode::OK && last.1.contains(q) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("recall never found {q:?}; last answer {last:?}");
}

/// The number of lines in `root`'s episodic log.
fn log_lines(root: &std::path::Path) -> usize {
    let log = std::fs::read(AgentRoot::new(root).episodic_jsonl()).unwrap();
    log.iter().filter(|b| **b == b'\n').count()
}

/// Learn `seed` for `root`, wait until recall finds it, then delete `root`'s
/// `.agent/.dreamd/`, as `git clean -fdX` does. Returns the log's line count.
///
/// Before the delete, the indexer runs a coverage pass and acks it. After that
/// it has nothing left to write: no pending document, no ledger edge, and the
/// log identity it holds is the log's. Without it, the indexer's last persist
/// or its first resync of the new log can check the store after the delete,
/// and the request under test never meets the replaced store itself.
async fn seed_then_clean(
    router: &axum::Router,
    state: &AppState,
    root: &std::path::Path,
    seed: &str,
) -> usize {
    let (status, body) = learn_for(router, root, &format!("before the clean {seed}")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    recall_until_found(router, root, seed).await;
    let indexer = state
        .with_index_handle(root, |h| h.sender())
        .await
        .expect("the store is live before the delete");
    let (tx, rx) = oneshot::channel();
    indexer
        .send(crate::server::IndexerMsg::Resync { ack: Some(tx) })
        .await
        .expect("indexer is running");
    rx.await.expect("resync acked").expect("resync succeeds");
    std::fs::remove_dir_all(AgentRoot::new(root).dreamd_dir()).expect("remove .dreamd/");
    log_lines(root)
}

/// The `201` body's `deduplicated` flag, asserting the status.
fn created(what: &str, (status, body): (StatusCode, String)) -> bool {
    assert_eq!(status, StatusCode::CREATED, "{what}: {body}");
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    json["deduplicated"].as_bool().expect("deduplicated")
}

/// DRM-95 test 1: the boot project's `.dreamd/` is deleted under `watch`. The
/// next learn is refused by the boot coordinator, which retires the boot pair,
/// and is sent again on a reopened runtime: `201`, written once, recallable,
/// and the boot root is now served from the runtime map. A dream works too.
#[tokio::test]
async fn a_replaced_boot_store_reopens_on_the_next_learn() {
    let (_dir_a, _dir_b, canonical_a, _canonical_b, state) = make_routing_state();
    let router = build_router(state.clone());
    let before = seed_then_clean(&router, &state, &canonical_a, "alpha95").await;
    assert_eq!(state.runtimes.lock().unwrap().len(), 0, "precondition");

    let dedup = created(
        "learn",
        learn_for(&router, &canonical_a, "after the clean omega95").await,
    );

    assert!(!dedup, "a new learning, not a dedup hit");
    assert_eq!(log_lines(&canonical_a), before + 1, "written exactly once");
    recall_until_found(&router, &canonical_a, "omega95").await;
    recall_until_found(&router, &canonical_a, "alpha95").await;
    assert_eq!(
        state.runtimes.lock().unwrap().len(),
        1,
        "the retired boot root is served from the runtime map"
    );
    let (status, body) = request_for(&router, "POST", "/api/v1/dream", &canonical_a, None).await;
    assert_eq!(status, StatusCode::OK, "dream: {body}");
    assert!(AgentRoot::new(&canonical_a)
        .dreamd_dir()
        .join("writer.lock")
        .exists());
}

/// DRM-95 test 2: for a project the runtime map serves, the first request
/// after the delete is a recall. It finds the event from before the delete:
/// the reopen's coverage pass indexes the log. A learn after it lands once.
#[tokio::test]
async fn a_replaced_project_store_reopens_on_the_next_recall() {
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state();
    let router = build_router(state.clone());
    let before = seed_then_clean(&router, &state, &canonical_b, "alpha95").await;

    let (status, body) = request_for(
        &router,
        "GET",
        "/api/v1/recall?q=alpha95&k=5",
        &canonical_b,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "recall: {body}");
    assert!(
        body.contains("alpha95"),
        "the reopen indexes the log: {body}"
    );

    let dedup = created(
        "learn",
        learn_for(&router, &canonical_b, "after the clean omega95").await,
    );
    assert!(!dedup);
    assert_eq!(log_lines(&canonical_b), before + 1, "written exactly once");
    recall_until_found(&router, &canonical_b, "omega95").await;
}

/// DRM-95 test 5: for a map project the first request after the delete is a
/// learn. The stale runtime's coordinator refuses it, and it lands once on the
/// reopened runtime.
#[tokio::test]
async fn a_replaced_project_store_reopens_on_the_next_learn() {
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state();
    let router = build_router(state.clone());
    let before = seed_then_clean(&router, &state, &canonical_b, "alpha95").await;

    let dedup = created(
        "learn",
        learn_for(&router, &canonical_b, "after the clean omega95").await,
    );

    assert!(!dedup);
    assert_eq!(log_lines(&canonical_b), before + 1, "written exactly once");
    recall_until_found(&router, &canonical_b, "omega95").await;
    recall_until_found(&router, &canonical_b, "alpha95").await;
}

/// DRM-95 test 6: for a map project the first request after the delete is a
/// dream. The stale runtime's coordinator refuses to prepare, and the cycle
/// runs on the reopened runtime.
#[tokio::test]
async fn a_replaced_project_store_reopens_on_the_next_dream() {
    let (_dir_a, _dir_b, _canonical_a, canonical_b, state) = make_routing_state();
    let router = build_router(state.clone());
    seed_then_clean(&router, &state, &canonical_b, "alpha95").await;

    let (status, body) = request_for(&router, "POST", "/api/v1/dream", &canonical_b, None).await;

    assert_eq!(status, StatusCode::OK, "dream: {body}");
    assert!(AgentRoot::new(&canonical_b)
        .dreamd_dir()
        .join("writer.lock")
        .exists());
}

/// DRM-95 test 7: all of the boot project's `.agent/` is deleted and set up
/// again, as deleting `.agent/` and running `dreamd setup` does. The next
/// learn lands in the new store, which holds only it.
#[tokio::test]
async fn a_store_deleted_and_set_up_again_takes_the_next_learn() {
    let (_dir_a, _dir_b, canonical_a, _canonical_b, state) = make_routing_state();
    let router = build_router(state.clone());
    seed_then_clean(&router, &state, &canonical_a, "alpha95").await;
    let agent = AgentRoot::new(&canonical_a);
    std::fs::remove_dir_all(agent.agent_dir()).expect("remove .agent/");
    std::fs::create_dir_all(agent.agent_dir()).expect("set .agent/ up again");

    let dedup = created(
        "learn",
        learn_for(&router, &canonical_a, "in the new store omega95").await,
    );

    assert!(!dedup);
    assert_eq!(
        log_lines(&canonical_a),
        1,
        "the new log holds only the new learning"
    );
    recall_until_found(&router, &canonical_a, "omega95").await;
}

/// DRM-95 test 3: the first request after the boot store's delete is a dream.
/// The boot coordinator refuses to prepare, and the cycle runs again on the
/// reopened runtime.
#[tokio::test]
async fn a_replaced_boot_store_reopens_on_the_next_dream() {
    let (_dir_a, _dir_b, canonical_a, _canonical_b, state) = make_routing_state();
    let router = build_router(state.clone());
    seed_then_clean(&router, &state, &canonical_a, "alpha95").await;

    let (status, body) = request_for(&router, "POST", "/api/v1/dream", &canonical_a, None).await;

    assert_eq!(status, StatusCode::OK, "dream: {body}");
    assert_eq!(
        state.runtimes.lock().unwrap().len(),
        1,
        "reopened in the map"
    );
}

/// DRM-95 test 4: another writer took the new store's lock first. Requests
/// get the lock-busy answer while it holds the lock, and reopen once it is
/// free. Nothing is written while it holds the lock.
#[tokio::test]
async fn a_replaced_store_reopens_once_another_writer_lets_go() {
    let (_dir_a, _dir_b, canonical_a, _canonical_b, state) = make_routing_state();
    let router = build_router(state.clone());
    let before = seed_then_clean(&router, &state, &canonical_a, "alpha95").await;
    let other = WriterLock::acquire(&AgentRoot::new(&canonical_a), WriterKind::Dream)
        .expect("the new store's lock is free");

    let (status, body) = learn_for(&router, &canonical_a, "while held omega95").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body.contains(&format!(
            "project writer lock is held by pid {} (dream)",
            std::process::id()
        )),
        "{body}"
    );
    assert_eq!(log_lines(&canonical_a), before, "nothing written");

    drop(other);
    let dedup = created(
        "learn",
        learn_for(&router, &canonical_a, "after release omega95").await,
    );
    assert!(!dedup);
    assert_eq!(log_lines(&canonical_a), before + 1);
    recall_until_found(&router, &canonical_a, "omega95").await;
}

/// DMD-129: recall carries `withheld: {count, reason}` while the review is
/// on or a lesson is held, and no `withheld` key otherwise.
#[tokio::test]
async fn recall_reports_lessons_withheld_for_review() {
    let (dir, root_str, router) = real_router_with_dir();
    let agent_root = AgentRoot::new(dir.path());
    std::fs::create_dir_all(agent_root.dreamd_dir()).unwrap();

    let (status, json) = recall_of(&router, &root_str, "anything").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(
        json.get("withheld").is_none(),
        "unchanged by default: {json}"
    );

    let config = agent_root.dreamd_dir().join("config.toml");
    std::fs::write(&config, "[trust]\nreview = \"on\"\n").unwrap();
    let (_, json) = recall_of(&router, &root_str, "anything").await;
    assert_eq!(
        json["withheld"],
        serde_json::json!({"count": 0, "reason": "held_for_review"}),
        "{json}"
    );

    // One open hold.
    let review = agent_root.provenance_review();
    std::fs::create_dir_all(review.parent().unwrap()).unwrap();
    std::fs::write(
        &review,
        "{\"schema_version\":\"review/1.0\",\"at\":\"2026-12-09T00:00:00Z\",\"decision\":\"held\",\
         \"lesson_id\":\"lsn_evt_01ARZ3NDEKTSV4RRFFQ69G5FA0\",\"body_sha256\":\"00\",\
         \"cluster_key\":\"rust::eh\",\"label\":\"unknown\",\"rank\":0}\n",
    )
    .unwrap();
    std::fs::create_dir_all(agent_root.held_dir()).unwrap();
    let (_, json) = recall_of(&router, &root_str, "anything").await;
    assert_eq!(json["withheld"]["count"], 1, "{json}");

    // The review switched off: the held lesson is still not served, so it is
    // still counted.
    std::fs::write(&config, "[trust]\nreview = \"off\"\n").unwrap();
    let (_, json) = recall_of(&router, &root_str, "anything").await;
    assert_eq!(json["withheld"]["count"], 1, "{json}");
    assert_eq!(json["withheld"]["reason"], "held_for_review", "{json}");
}

/// DMD-130: `min_trust=` leaves out hits below it before top-k and adds a
/// `filtered` count; an unknown name is a 400; without it recall is
/// unchanged.
#[tokio::test]
async fn recall_min_trust_filters_and_counts() {
    let (dir, _root_str, router) = real_router_with_dir();
    let root = dir.path();
    let (status, body) = learn_for(&router, root, "zeta130 filter probe").await;
    assert!(status.is_success(), "{body}");
    recall_until_found(&router, root, "zeta130").await;

    let get = |q: String| {
        let router = router.clone();
        async move {
            let (status, body) = request_for(&router, "GET", &q, root, None).await;
            let json: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            (status, json, body)
        }
    };

    let (_, json, _) = get("/api/v1/recall?q=zeta130&k=5".into()).await;
    assert!(
        json.get("filtered").is_none(),
        "unchanged by default: {json}"
    );
    let label = json["results"][0]["trust"]["label"]
        .as_str()
        .unwrap()
        .to_owned();

    // At the hit's own label it is kept, and the count is 0.
    let (status, json, _) = get(format!("/api/v1/recall?q=zeta130&k=5&min_trust={label}")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["results"].as_array().unwrap().len(), 1, "{json}");
    assert_eq!(
        json["filtered"],
        serde_json::json!({"count": 0, "reason": "below_min_trust", "min_trust": label}),
        "{json}"
    );

    // Above every label an append can earn without a client: left out.
    let (_, json, _) = get("/api/v1/recall?q=zeta130&k=5&min_trust=daemon".into()).await;
    assert_eq!(json["results"], serde_json::json!([]), "{json}");
    assert_eq!(json["filtered"]["count"], 1, "{json}");

    let (status, _, body) = get("/api/v1/recall?q=zeta130&min_trust=trusted".into()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("unknown label \\\"trusted\\\""), "{body}");
}

/// DMD-10: `mode=exact` also searches the decay archive and marks its hits
/// `archived: true`; default recall does not see them and carries no
/// `archived` key; an unknown mode is a 400.
#[tokio::test]
async fn recall_mode_exact_reads_the_decay_archive() {
    let (dir, _root_str, router) = real_router_with_dir();
    let root = dir.path();
    let (status, body) = learn_for(&router, root, "omega10 live probe").await;
    assert!(status.is_success(), "{body}");
    recall_until_found(&router, root, "omega10").await;

    // A note decay archived long ago, in the archive's own line format.
    let agent = crate::layout::AgentRoot::new(root.to_path_buf());
    std::fs::create_dir_all(agent.snapshots_dir()).unwrap();
    let archived = AgentLearning {
        x_source: None,
        schema_version: "1.0.0".to_string(),
        id: dreamd_protocol::EventId::parse("evt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap(),
        timestamp: chrono::DateTime::from_timestamp(1_600_000_000, 0).unwrap(),
        pain: 5.0,
        importance: 5.0,
        pinned: false,
        skill_action: "rust::test".to_string(),
        source_harness: "claude-code".to_string(),
        content: "omega10 archived probe".to_string(),
    };
    std::fs::write(
        agent.snapshot_file("2020-12-13"),
        format!("{}\n", serde_json::to_string(&archived).unwrap()),
    )
    .unwrap();

    let get = |q: &'static str| {
        let router = router.clone();
        async move {
            let (status, body) = request_for(&router, "GET", q, root, None).await;
            let json: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            (status, json, body)
        }
    };

    let (status, json, body) = get("/api/v1/recall?q=omega10&k=5").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(json["results"].as_array().unwrap().len(), 1, "{json}");
    assert!(!body.contains("archived"), "{body}");

    let (status, json, _) = get("/api/v1/recall?q=omega10&k=5&mode=exact").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let hits = json["results"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "{json}");
    let old = hits
        .iter()
        .find(|h| h["id"] == "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV")
        .unwrap_or_else(|| panic!("{json}"));
    assert_eq!(old["archived"], true, "{json}");
    assert_eq!(old["salience"], 1.0, "{json}");
    assert!(hits.iter().all(|h| h["score"] == h["bm25"]), "{json}");

    let (status, _, body) = get("/api/v1/recall?q=omega10&mode=fuzzy").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("\\\"default\\\" or \\\"exact\\\""), "{body}");
}

/// DMD-11: `POST /api/v1/learn` stores a valid `x_source`, and recall
/// reports the tier it computes, never one the caller sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn learn_with_a_code_pointer_recalls_as_cited() {
    let (dir, _root_str, router) = real_router_with_dir();
    let root = dir.path();
    let (commit, sha) = crate::sources::commit_server_rs(root);
    let pointer = serde_json::json!({
        "kind": "code", "commit": commit, "path": "src/server.rs",
        "lines": "4-5", "sha256": sha,
    });
    let mut body = sample_body("rust::http::port", "sigma11 port is 8080");
    body["x_source"] = pointer.clone();
    // A tier sent on append has no field and is ignored.
    body["tier"] = serde_json::json!("VERBATIM");
    body["x_tier"] = serde_json::json!("VERBATIM");
    let (status, out) = request_for(&router, "POST", "/api/v1/learn", root, Some(body)).await;
    assert!(status.is_success(), "{out}");
    let (status, out) = learn_for(&router, root, "sigma11 no pointer").await;
    assert!(status.is_success(), "{out}");
    recall_until_found(&router, root, "sigma11").await;

    let line = std::fs::read_to_string(AgentRoot::new(root).episodic_jsonl()).unwrap();
    assert!(line.contains(&format!(
        r#""x_source":{{"kind":"code","commit":"{commit}","path":"src/server.rs","lines":"4-5","sha256":"{sha}"}}"#
    )), "{line}");
    assert!(!line.contains("VERBATIM"), "{line}");

    for mode in ["", "&mode=exact"] {
        let (status, out) = request_for(
            &router,
            "GET",
            &format!("/api/v1/recall?q=sigma11&k=5{mode}"),
            root,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{out}");
        let json: serde_json::Value = serde_json::from_str(&out).unwrap();
        let hits = json["results"].as_array().unwrap();
        assert_eq!(hits.len(), 2, "{json}");
        let cited = hits
            .iter()
            .find(|h| h["content"] == "sigma11 port is 8080")
            .unwrap_or_else(|| panic!("{json}"));
        // The note says 8080 and the line says 8081: CITED checks the span,
        // not the claim.
        assert_eq!(cited["tier"], "CITED", "{json}");
        assert_eq!(cited["x_source"], pointer, "{json}");
        let bare = hits
            .iter()
            .find(|h| h["content"] == "sigma11 no pointer")
            .unwrap_or_else(|| panic!("{json}"));
        assert_eq!(bare["tier"], "REPORTED", "{json}");
        assert!(bare.get("x_source").is_none(), "{json}");
    }
}

/// DMD-11: a malformed pointer is refused at append with one message, and
/// nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn learn_refuses_a_malformed_pointer() {
    let (dir, _root_str, router) = real_router_with_dir();
    let root = dir.path();
    let cases = [
        (
            serde_json::json!({"kind": "url", "href": "https://example.invalid"}),
            crate::ingress::SOURCE_SHAPE_MESSAGE.to_owned(),
        ),
        (
            serde_json::json!("src/server.rs"),
            crate::ingress::SOURCE_SHAPE_MESSAGE.to_owned(),
        ),
        (
            serde_json::json!({"kind": "code", "commit": "abc", "path": "a.rs", "lines": "1-2", "sha256": "0".repeat(64)}),
            "x_source.commit must be".to_owned(),
        ),
        (
            serde_json::json!({"kind": "code", "commit": "a".repeat(40), "path": "../a.rs", "lines": "1-2", "sha256": "0".repeat(64)}),
            "x_source.path must be".to_owned(),
        ),
        (
            serde_json::json!({"kind": "code", "commit": "a".repeat(40), "path": "a.rs", "lines": "2-1", "sha256": "0".repeat(64)}),
            "x_source.lines must be".to_owned(),
        ),
        (
            serde_json::json!({"kind": "blob", "sha256": "ABC"}),
            "x_source.sha256 must be".to_owned(),
        ),
        (
            serde_json::json!({"kind": "code", "commit": "a".repeat(40), "path": "a/".repeat(300) + "b.rs", "lines": "1-2", "sha256": "0".repeat(64)}),
            "x_source must serialize to at most 512 bytes".to_owned(),
        ),
    ];
    for (pointer, want) in cases {
        let mut body = sample_body("rust::http::port", "tau11 bad pointer");
        body["x_source"] = pointer.clone();
        let (status, out) = request_for(&router, "POST", "/api/v1/learn", root, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{pointer}: {out}");
        assert!(out.contains(&want.replace('"', "\\\"")), "{pointer}: {out}");
    }
    let log = std::fs::read_to_string(AgentRoot::new(root).episodic_jsonl()).unwrap_or_default();
    assert!(!log.contains("tau11"), "{log}");
}

/// DMD-101: `POST /api/v1/capture` stores the bytes; exact recall over HTTP
/// returns the chunk that holds a detail, VERBATIM, with a blob pointer that
/// names its lines; default recall returns no observation; a bad kind is a
/// 400 and writes nothing.
#[tokio::test]
async fn capture_then_exact_recall_reads_verbatim() {
    let (dir, _root_str, router) = real_router_with_dir();
    let root = dir.path();
    let (status, out) = learn_for(&router, root, "tau101 a note").await;
    assert!(status.is_success(), "{out}");
    recall_until_found(&router, root, "tau101").await;

    let mut content = String::new();
    for i in 1..=200 {
        if i == 150 {
            content.push_str("panic: tau101 detail deep in the output\n");
        } else {
            content.push_str(&format!(
                "line {i} of a long tool output with padding words\n"
            ));
        }
    }
    let body = serde_json::json!({
        "content": content, "kind": "tool_output",
        "label": "cargo run", "source_harness": "claude-code",
    });
    let (status, out) = request_for(&router, "POST", "/api/v1/capture", root, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    let obs: serde_json::Value = serde_json::from_str(&out).unwrap();
    let id = obs["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("obs_"), "{obs}");
    assert_eq!(
        obs["sha256"],
        crate::sources::sha256_hex(content.as_bytes())
    );

    let bad = serde_json::json!({
        "content": "x", "kind": "photo", "source_harness": "claude-code",
    });
    let (status, out) = request_for(&router, "POST", "/api/v1/capture", root, Some(bad)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{out}");
    let agent = AgentRoot::new(root);
    assert_eq!(crate::captures::read_observations(&agent).unwrap().len(), 1);

    let (status, out) =
        request_for(&router, "GET", "/api/v1/recall?q=tau101&k=5", root, None).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert!(!out.contains("obs_"), "{out}");

    let (status, out) = request_for(
        &router,
        "GET",
        "/api/v1/recall?q=tau101&k=5&mode=exact",
        root,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    let hit = json["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == id.as_str())
        .unwrap_or_else(|| panic!("{json}"))
        .clone();
    assert_eq!(hit["tier"], "VERBATIM", "{hit}");
    assert_eq!(hit["x_source"]["kind"], "blob", "{hit}");
    assert_eq!(hit["x_source"]["sha256"], obs["sha256"], "{hit}");
    let lines = hit["x_source"]["lines"].as_str().unwrap();
    let (s, e) = lines.split_once('-').unwrap();
    let (s, e): (usize, usize) = (s.parse().unwrap(), e.parse().unwrap());
    assert!(s <= 150 && 150 <= e, "{lines}");
    assert!(
        hit["content"].as_str().unwrap().contains("tau101 detail"),
        "{hit}"
    );
    assert!(hit.get("archived").is_none(), "{hit}");
    assert!(hit.get("truncated").is_none(), "{hit}");

    // DMD-262: a capture the caller marks as part of an output keeps the
    // mark on its record and on its recall hit.
    let part = serde_json::json!({
        "content": "head of tau262 output\n", "kind": "tool_output",
        "source_harness": "claude-code",
        "truncated": {"by": "claude-code", "original_bytes": 36900},
    });
    let (status, out) = request_for(&router, "POST", "/api/v1/capture", root, Some(part)).await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    let part: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(part["truncated"]["by"], "claude-code", "{part}");
    let (status, out) = request_for(
        &router,
        "GET",
        "/api/v1/recall?q=tau262&k=5&mode=exact",
        root,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    let hit = &json["results"][0];
    assert_eq!(hit["id"], part["id"], "{json}");
    assert_eq!(hit["tier"], "VERBATIM", "{hit}");
    assert_eq!(
        hit["truncated"],
        serde_json::json!({"by": "claude-code", "original_bytes": 36900}),
        "{hit}"
    );
}

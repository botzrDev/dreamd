//! `dreamd dream` — run a dream cycle from the CLI.
//!
//! ## Execution modes
//!
//! 1. **Daemon proxy** (default on Unix when `dreamd watch` owns the project):
//!    `POST /api/v1/dream` over the UDS. Returns early on HTTP 409 (cycle in progress).
//! 2. **In-process** (no daemon, or `--no-commit`): runs the full cycle via
//!    [`dreamd_core::dream_cycle::run_in_process`], the in-process caller of
//!    [`dreamd_core::dream_cycle::run_guarded_cycle`]. It takes the project
//!    writer lock first, so `--no-commit` against a live daemon refuses instead
//!    of running a second writer.
//!
//! Off Unix there is no proxy (`try_proxy_to_daemon` is Unix-only): the command
//! always runs in-process, and refuses at the writer lock while a daemon holds
//! the project.
//!
//! `--no-commit` and `--dry` (below) are the only flags that skip the proxy.
//! `--no-llm` (AILAB-204)
//! travels *through* it as the `x-dreamd-no-llm: 1` header — skipping the daemon
//! to honor it locally would run a second writer against a JSONL the daemon's
//! coordinator owns. `--share-personal` (AILAB-199) follows the same rule, as
//! `x-dreamd-share-personal: 1`, for the same reason.
//!
//! ## WAL protocol
//!
//! The in-process path stages every output, then writes one redo
//! [`dream_in_progress.wal`](dreamd_core::wal::RedoWal) as its commit point and
//! applies it. `--no-commit` skips the git autobiography commit but still runs
//! the full cycle, including the autobiography start check and its baseline.
//!
//! ## Autobiography notice
//!
//! When the git commit is held, `dreamd dream` prints why and which files on its
//! own line after `dream cycle complete …`, in-process and through the proxy
//! ([`AutobiographyReport::notice`], BZR-1467).
//!
//! ## `--dry` contract
//!
//! [`run_dry`] previews the cycle and writes nothing: it prints the `LESSONS.md`
//! this cycle *would* persist (or reports that it would retire the file) and
//! returns. It is the one dream path that **skips the daemon proxy** — the
//! inverse of `--no-llm`, which must travel through it. A `POST /api/v1/dream`
//! is a write by definition, so proxying a dry run would perform the very
//! mutation the flag exists to avoid (AILAB-341). `--no-commit` is meaningless
//! alongside `--dry` and is ignored rather than rejected.
//!
//! `--auto` is deprecated (BZR-1245); `cli.rs` prints the notice and this
//! module never sees the flag.

use std::fmt;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use dreamd_core::autobiography::AutobiographyReport;
use dreamd_core::dream_cycle::{self, DreamCycleError};

/// Errors produced by the `dreamd dream` command.
#[derive(Debug)]
pub enum DreamCliError {
    /// The in-process cycle failed, including a refusal at the writer lock.
    DreamCycle(DreamCycleError),
    /// Failure writing output or building the proxy's runtime, or a
    /// `SOURCE_DATE_EPOCH` that is not an integer.
    Io(std::io::Error),
    /// HTTP 409 from the daemon — a cycle is already running for this project.
    DaemonInProgress,
    /// The daemon proxy failed (transport, or a non-404/409 daemon status).
    DaemonProxy(String),
}

impl fmt::Display for DreamCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DreamCycle(e) => write!(f, "dream cycle error: {e}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::DaemonInProgress => {
                write!(
                    f,
                    "a dream cycle is already running for this project (daemon)"
                )
            }
            Self::DaemonProxy(s) => write!(f, "daemon proxy error: {s}"),
        }
    }
}

impl std::error::Error for DreamCliError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DreamCycle(e) => Some(e),
            Self::DaemonInProgress | Self::DaemonProxy(_) => None,
            Self::Io(e) => Some(e),
        }
    }
}

impl From<std::io::Error> for DreamCliError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Run the full dream cycle from the CLI.
///
/// `no_llm` forces the deterministic lesson body on whichever path runs; it does
/// not change *which* path runs. `share_personal` (AILAB-199) is per-call consent
/// to put `.agent/personal/` in the composition prompt and likewise does not
/// change which path runs — it travels through the proxy as a header, or is
/// taken directly by the in-process cycle.
pub fn run(
    project_root: &Path,
    out: &mut impl Write,
    no_commit: bool,
    no_llm: bool,
    share_personal: bool,
) -> Result<(), DreamCliError> {
    // If a daemon owns this project, proxy the cycle to it (one writer,
    // WEG-271). --no-commit always runs in-process (determinism / commit
    // semantics the HTTP API can't express). `no_llm` is passed into the proxy,
    // never AND-ed into this condition.
    #[cfg(unix)]
    if !no_commit {
        let sock = dreamd_core::client::resolve_daemon_socket();
        if let Some(decided) = try_proxy_to_daemon(sock, project_root, out, no_llm, share_personal)?
        {
            return Ok(decided); // daemon ran it (409 already surfaced as Err)
        }
        // None → no daemon for this project; fall through to in-process.
    }

    let now_sec = resolve_now_sec()?;

    // The sequencer owns the 409 guard and the autobiography start check. Under
    // `--no-commit` it still runs the check and records the baseline, and skips
    // only the commit (BZR-1467 D4).
    let result =
        dream_cycle::run_in_process(project_root, now_sec, no_commit, no_llm, share_personal)
            .map_err(DreamCliError::DreamCycle)?;

    let decayed_count = result.decay.decayed_ids.len();
    let kept_count = result.decay.kept_count;

    writeln!(
        out,
        "dream cycle complete ({decayed_count} events decayed, {kept_count} kept)",
    )?;
    let root = dreamd_core::layout::AgentRoot::new(project_root);
    for line in dream_cycle::cycle_notices(
        &root,
        no_llm,
        dreamd_core::llm::no_key_for(project_root).as_ref(),
        dream_cycle::KeyHolder::Command,
        result.lesson_held.as_ref(),
    ) {
        writeln!(out, "{line}")?;
    }
    let report = result.autobiography.as_ref().map(AutobiographyReport::from);
    write_notice(out, report.as_ref())?;
    Ok(())
}

/// Print the autobiography notice, when the commit was held (BZR-1467 D9).
fn write_notice(out: &mut impl Write, report: Option<&AutobiographyReport>) -> std::io::Result<()> {
    if let Some(line) = report.and_then(AutobiographyReport::notice) {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// Attempt to proxy the cycle to a running daemon over the UDS.
///
/// `sock` is the resolved daemon socket (`run` passes
/// `client::resolve_daemon_socket()`); `None` means unresolved.
///
/// `Ok(Some(()))` → the daemon ran it (caller returns success). `Ok(None)` →
/// no daemon owns this project (socket unresolved, unreachable, or 404
/// not-registered); the caller runs the in-process cycle. `Err(..)` → a 409
/// (cycle already running) or a genuine proxy failure; the caller must not run
/// in-process (that would race the coordinator).
#[cfg(unix)]
fn try_proxy_to_daemon(
    sock: Option<std::path::PathBuf>,
    project_root: &Path,
    out: &mut impl Write,
    no_llm: bool,
    share_personal: bool,
) -> Result<Option<()>, DreamCliError> {
    use dreamd_core::client::{proxy_dream_cycle, DreamProxyOutcome};

    let Some(sock) = sock else {
        return Ok(None);
    };
    let outcome = tokio::runtime::Runtime::new()?
        .block_on(proxy_dream_cycle(
            &sock,
            project_root,
            no_llm,
            share_personal,
        ))
        .map_err(|e| DreamCliError::DaemonProxy(e.to_string()))?;
    match outcome {
        DreamProxyOutcome::Ran {
            autobiography: report,
            notices,
        } => {
            writeln!(out, "dream cycle complete (via daemon)")?;
            for line in &notices {
                writeln!(out, "{line}")?;
            }
            write_notice(out, report.as_ref())?;
            Ok(Some(()))
        }
        DreamProxyOutcome::InProgress => Err(DreamCliError::DaemonInProgress),
        DreamProxyOutcome::NotReachable | DreamProxyOutcome::ProjectNotRegistered => Ok(None),
    }
}

/// What a `--dry` preview decided the cycle would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DryOutcome {
    /// A cluster promoted; the would-be `LESSONS.md` was written to `out`.
    WouldWrite,
    /// Nothing promoted; a real cycle would unlink `LESSONS.md` (AILAB-699).
    /// Nothing was written to `out`, and the file on disk is untouched.
    WouldRetire,
}

/// Preview the dream cycle and write nothing (AILAB-341).
///
/// Writes the `LESSONS.md` bytes a real cycle would persist to `out` when a
/// cluster promotes, so the operator can diff composed prose against the raw
/// JSONL without mutating `.agent/`. Stdout carries only those bytes — the
/// human-facing banner is the caller's, on stderr — so the preview stays
/// pipe-clean. Under `no_llm` the bytes are reproducible and a subsequent real
/// cycle writes exactly them; with a live model the prose is that call's, so a
/// later cycle composes its own.
///
/// Unlike [`run`] this never consults the daemon. `--no-llm` travels *through*
/// the proxy because the daemon is the single writer; `--dry` skips it because
/// there is nothing to write and `POST /api/v1/dream` would write anyway.
/// `no_commit` is not a parameter: with no writes there is no commit to skip.
///
/// `share_personal` therefore cannot travel as a header here and is taken
/// in-process (AILAB-199). Dropping it on this path would be the worse of the
/// two errors it could make: the preview exists to show the operator the prompt
/// the real cycle will send, and one that silently omitted the consented bytes
/// would misreport exactly the disclosure the flag is about.
pub fn run_dry(
    project_root: &Path,
    out: &mut impl Write,
    no_llm: bool,
    share_personal: bool,
) -> Result<DryOutcome, DreamCliError> {
    let now_sec = resolve_now_sec()?;
    let preview = dream_cycle::preview_in_process(project_root, now_sec, no_llm, share_personal)
        .map_err(DreamCliError::DreamCycle)?;

    match preview.lessons_markdown {
        Some(markdown) => {
            out.write_all(markdown.as_bytes())?;
            Ok(DryOutcome::WouldWrite)
        }
        None => Ok(DryOutcome::WouldRetire),
    }
}

/// Resolve the dream-cycle clock.
///
/// `SOURCE_DATE_EPOCH` (the reproducible-builds convention, an integer unix
/// timestamp) pins the clock so deterministic fixtures regenerate
/// byte-identically; absent → the wall clock. Reading an env var rather than
/// adding a flag keeps the `dreamd dream` clap surface — and its byte-locked
/// help snapshot — unchanged.
fn resolve_now_sec() -> Result<i64, DreamCliError> {
    match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(raw) => parse_epoch_override(&raw),
        Err(_) => Ok(SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64),
    }
}

/// Parse a `SOURCE_DATE_EPOCH` value into a unix-second count.
///
/// Surrounding whitespace is tolerated; anything else fails with
/// [`std::io::ErrorKind::InvalidInput`] rather than silently falling back to
/// the wall clock (a malformed pin would defeat the determinism it requests).
fn parse_epoch_override(raw: &str) -> Result<i64, DreamCliError> {
    raw.trim().parse::<i64>().map_err(|_| {
        DreamCliError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "SOURCE_DATE_EPOCH must be an integer unix timestamp",
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;
    use std::fs;

    #[test]
    fn parse_epoch_override_accepts_integer() {
        assert_eq!(parse_epoch_override("1748520000").unwrap(), 1_748_520_000);
    }

    #[test]
    fn parse_epoch_override_trims_whitespace() {
        assert_eq!(
            parse_epoch_override("  1748520000\n").unwrap(),
            1_748_520_000
        );
    }

    #[test]
    fn parse_epoch_override_rejects_non_integer() {
        let err = parse_epoch_override("not-a-number").unwrap_err();
        match err {
            DreamCliError::Io(e) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput),
            other => panic!("expected Io(InvalidInput), got {other:?}"),
        }
    }

    #[test]
    fn display_and_source_cover_all_variants() {
        let cycle = DreamCliError::DreamCycle(DreamCycleError::InProgress);
        assert!(cycle.to_string().contains("dream cycle error"));
        assert!(cycle.source().is_some());

        let io = DreamCliError::from(std::io::Error::other("write failed"));
        assert!(io.to_string().contains("I/O error"));
        assert!(io.source().is_some());

        let in_progress = DreamCliError::DaemonInProgress;
        assert!(in_progress.to_string().contains("already running"));
        assert!(in_progress.source().is_none());

        let proxy = DreamCliError::DaemonProxy("timeout".into());
        assert_eq!(proxy.to_string(), "daemon proxy error: timeout");
        assert!(proxy.source().is_none());
    }

    /// AILAB-341: a promoting store previews without touching `.agent/`.
    ///
    /// The clock is the wall clock (no `SOURCE_DATE_EPOCH` here), so the fixture
    /// events are stamped "now" to land inside the 7-day recurrence window.
    #[test]
    fn run_dry_previews_a_promoting_store_without_writing() {
        use chrono::Utc;
        use dreamd_core::consolidation::PROMOTION_THRESHOLD;
        use dreamd_core::layout::AgentRoot;
        use dreamd_protocol::{AgentLearning, EventId};

        let tmp = tempfile::tempdir().unwrap();
        let root = AgentRoot::new(tmp.path());
        fs::create_dir_all(root.episodic_jsonl().parent().unwrap()).unwrap();
        fs::create_dir_all(root.dreamd_dir()).unwrap();

        let now = Utc::now();
        let mut body = String::new();
        for i in 0..PROMOTION_THRESHOLD {
            let event = AgentLearning {
                x_source: None,
                schema_version: "1.0.0".to_string(),
                id: EventId::parse(&format!("evt_01ARZ3NDEKTSV4RRFFQ69G5F{i:0>2}"))
                    .expect("valid EventId"),
                timestamp: now,
                pain: 5.0,
                importance: 6.0,
                pinned: false,
                skill_action: "rust::error_handling".to_string(),
                source_harness: "test-harness".to_string(),
                content: format!("lesson body {i}"),
            };
            body.push_str(&serde_json::to_string(&event).unwrap());
            body.push('\n');
        }
        fs::write(root.episodic_jsonl(), &body).unwrap();

        let mut out = Vec::new();
        let outcome = run_dry(tmp.path(), &mut out, true, false).expect("dry run");

        assert_eq!(outcome, DryOutcome::WouldWrite);
        let stdout = String::from_utf8(out).unwrap();
        assert!(
            stdout.contains("prompt_version:"),
            "stdout is the would-be LESSONS.md, frontmatter included; got: {stdout}"
        );
        assert!(stdout.contains("rust::error_handling"), "got: {stdout}");

        assert!(
            !root.lessons_md().exists(),
            "--dry must not create LESSONS.md"
        );
        assert!(
            !root.semantic_dir().join("recurrence_counts.json").exists(),
            "--dry must not write the recurrence sidecar"
        );
        assert!(!root.wal_path().exists(), "--dry must not open a WAL");
        assert_eq!(
            fs::read_to_string(root.episodic_jsonl()).unwrap(),
            body,
            "--dry must not rewrite the episodic log"
        );
    }

    /// Nothing promotes (empty log): `WouldRetire`, and stdout stays empty so a
    /// piped `--dry` yields no bytes rather than an empty frontmatter file.
    #[test]
    fn run_dry_on_an_empty_store_reports_would_retire_with_empty_stdout() {
        let tmp = tempfile::tempdir().unwrap();
        let episodic = tmp.path().join(".agent/episodic");
        fs::create_dir_all(&episodic).unwrap();
        fs::write(episodic.join("AGENT_LEARNINGS.jsonl"), b"").unwrap();

        let mut out = Vec::new();
        let outcome = run_dry(tmp.path(), &mut out, true, false).expect("dry run");

        assert_eq!(outcome, DryOutcome::WouldRetire);
        assert!(out.is_empty(), "stdout must be empty on a retire preview");
    }

    /// BZR-1467 test 30: only a held commit prints a notice.
    #[test]
    fn write_notice_prints_only_for_a_skip() {
        for report in [
            None,
            Some(AutobiographyReport::Committed {
                commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
            }),
            Some(AutobiographyReport::Unchanged),
            Some(AutobiographyReport::NoRepo),
        ] {
            let mut out = Vec::new();
            write_notice(&mut out, report.as_ref()).unwrap();
            assert!(out.is_empty(), "{report:?} printed {out:?}");
        }

        let files = vec![".agent/semantic/LESSONS.md".to_string()];
        let mut out = Vec::new();
        write_notice(
            &mut out,
            Some(&AutobiographyReport::Skipped {
                reason: "user_dirty_tree".to_string(),
                files: files.clone(),
            }),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "{}\n",
                dreamd_core::autobiography::skip_message("user_dirty_tree", &files)
            )
        );
    }

    /// BZR-1467 test 29: the proxy path prints the daemon's notice. A fake
    /// daemon on a Unix socket answers the request with a held commit.
    #[cfg(unix)]
    #[test]
    fn proxy_prints_the_daemon_notice() {
        use std::io::{Read, Write as _};
        use std::os::unix::net::UnixListener;

        const BODY: &str = r#"{"status":"ok","autobiography":{"outcome":"skipped","reason":"user_dirty_tree","files":[".agent/semantic/LESSONS.md"]}}"#;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("dreamd.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let serve = |status: &str, body: &str| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap();
                    assert!(n > 0, "client closed before the request ended");
                    request.extend_from_slice(&buf[..n]);
                }
                // The daemon states its version (BZR-1519); without it the
                // proxy reports a daemon of unknown version.
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{}: {}\r\ncontent-length: {}\r\n\r\n{body}",
                    dreamd_core::daemon_client::VERSION_HEADER,
                    env!("CARGO_PKG_VERSION"),
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
                String::from_utf8(request).unwrap()
            };
            // DRM-122: the proxy asks the daemon its version first, on its
            // own connection.
            let probe = serve("400 Bad Request", "{}");
            assert!(probe.starts_with("GET /api/v1/health "), "got {probe}");
            serve("200 OK", BODY)
        });

        let mut out = Vec::new();
        let decided = try_proxy_to_daemon(
            Some(sock),
            Path::new("/some/project"),
            &mut out,
            false,
            false,
        )
        .unwrap();
        let request = server.join().unwrap();

        assert_eq!(decided, Some(()));
        assert!(request.starts_with("POST /api/v1/dream "), "got {request}");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "dream cycle complete (via daemon)\n{}\n",
                dreamd_core::autobiography::skip_message(
                    "user_dirty_tree",
                    &[".agent/semantic/LESSONS.md".to_string()]
                )
            )
        );
    }

    #[test]
    fn run_no_commit_completes_on_minimal_store() {
        let tmp = tempfile::tempdir().unwrap();
        let episodic = tmp.path().join(".agent/episodic");
        fs::create_dir_all(&episodic).unwrap();
        fs::write(episodic.join("AGENT_LEARNINGS.jsonl"), b"").unwrap();

        let mut out = Vec::new();
        run(tmp.path(), &mut out, true, true, false).unwrap();
        let stdout = String::from_utf8(out).unwrap();
        assert!(
            stdout.contains("dream cycle complete"),
            "expected completion line, got: {stdout}"
        );
        assert!(stdout.contains("events decayed"));
        assert!(stdout.contains("kept"));
    }
}

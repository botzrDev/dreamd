//! Layered runtime configuration (WEG-14).
//!
//! Precedence, low to high: hardcoded `Default` → user TOML
//! (`~/.config/dreamd/config.toml`, XDG-style) → project TOML
//! (`<project>/.agent/.dreamd/config.toml`). figment's `merge` is later-wins,
//! so files are merged in that order.
//!
//! Missing files contribute nothing (silent fallthrough). Malformed TOML
//! produces a typed [`ConfigError`]; this module never panics on the load
//! path (no `unwrap`, no `expect`).
//!
//! `provider` / `model` / `endpoint` are read by [`crate::llm`] (AILAB-204) to
//! build the dream cycle's LLM backend. `cost_cap_usd` is read and enforced by
//! the dream cycle (AILAB-196): the composition prompt is priced before the
//! call, and an over-cap estimate composes the deterministic body instead.
//! `DREAMD_LOG` env-var handling belongs to the tracing baseline (WEG-32) in
//! [`crate::observability`], not here.

use std::path::{Path, PathBuf};

use figment::{
    providers::{Format, Serialized, Toml},
    Figment,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Layered daemon configuration. `#[serde(default)]` makes every field
/// optional in source TOML — a missing key falls through to [`Default`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Redact known secret shapes in `content` on every append. Default `true`.
    pub redaction: bool,
    /// Parsed and merged like any other key, but nothing reads it: the log
    /// filter is the `DREAMD_LOG` environment variable (default: dreamd's
    /// targets at info, libraries at warn). Kept so existing `config.toml`
    /// files that set it still parse.
    pub log_level: String,
    /// Dream-cycle scheduling mode. Only `"manual"` is supported; `"auto"` is
    /// rejected with [`AUTO_MODE_UNSUPPORTED`].
    pub dream_cycle_mode: DreamCycleMode,
    /// LLM provider id (`"anthropic"` | `"openai"`). Read by [`crate::llm`]
    /// (AILAB-204). Empty — the default — lets genai infer the provider from
    /// the model name.
    pub provider: String,
    /// LLM model id. Read by [`crate::llm`] (AILAB-204).
    pub model: String,
    /// Base URL override for the LLM provider. Read by [`crate::llm`]
    /// (AILAB-204). Empty — the default — uses the provider's own endpoint.
    pub endpoint: String,
    /// Per-cycle USD spend cap. **Enforced** by the dream cycle
    /// (AILAB-196): [`crate::llm::estimate_prompt_cost`] prices the composition
    /// prompt before the model call, and an over-cap estimate skips the call
    /// and writes the deterministic exemplar body.
    pub cost_cap_usd: f64,
    /// How many promoted clusters a dream cycle writes a lesson for (DMD-145):
    /// the top ones by salience, at most [`MAX_LESSON_CLUSTERS`]. Default 1,
    /// the one-lesson behavior of every release before it. A value of 0 is
    /// read as 1 and one above the maximum as the maximum
    /// ([`Config::lesson_cluster_limit`]). With the LLM on, each lesson is its
    /// own model call, and `cost_cap_usd` caps the cycle's total.
    pub lesson_clusters: usize,
    /// The `[trust]` table: the opt-in review of lessons (DMD-129).
    pub trust: TrustConfig,
}

/// The `[trust]` table (DMD-129). Off by default: with `review = "off"`
/// every lesson is promoted as before and nothing is held.
///
/// Note for 2.0: the review is the first consumer of the one-gate design
/// (DMD-36). Once that gate exists, the hold should route through it. There
/// is no gate code yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrustConfig {
    /// `"off"` (the default) or `"on"`. With it on, a dream cycle holds a
    /// lesson whose trust label is below [`TrustConfig::review_min`] for
    /// review instead of writing it to `LESSONS.md`.
    pub review: ReviewMode,
    /// The lowest label a lesson needs to be promoted while the review is
    /// on. Default `legacy`, so switching the review on holds only `unknown`
    /// lessons. A label name this version does not know is a config error.
    pub review_min: ReviewMin,
}

impl TrustConfig {
    /// Whether the review is on.
    #[must_use]
    pub fn review_on(&self) -> bool {
        self.review == ReviewMode::On
    }
}

/// `trust.review`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewMode {
    /// Every lesson is promoted as before. Nothing is held.
    #[default]
    Off,
    /// A lesson below `trust.review_min` is held for review.
    On,
}

/// `trust.review_min`: a trust label name, checked when the config loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewMin(pub crate::labels::Label);

impl Default for ReviewMin {
    fn default() -> Self {
        Self(crate::labels::Label::Legacy)
    }
}

impl Serialize for ReviewMin {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.0.as_str())
    }
}

impl<'de> Deserialize<'de> for ReviewMin {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let name = String::deserialize(d)?;
        crate::labels::Label::from_name(&name)
            .map(Self)
            .ok_or_else(|| {
                let known: Vec<&str> = crate::labels::Label::ALL
                    .iter()
                    .map(|l| l.as_str())
                    .collect();
                serde::de::Error::custom(format!(
                    "trust.review_min: unknown label \"{name}\"; use one of {}",
                    known.join(", ")
                ))
            })
    }
}

/// The most lesson clusters one dream cycle serves (DMD-145).
pub const MAX_LESSON_CLUSTERS: usize = 64;

impl Config {
    /// [`Config::lesson_clusters`] held to `1..=MAX_LESSON_CLUSTERS`.
    #[must_use]
    pub fn lesson_cluster_limit(&self) -> usize {
        self.lesson_clusters.clamp(1, MAX_LESSON_CLUSTERS)
    }
}

/// Dream-cycle scheduling mode. Flat key `dream_cycle_mode` with values
/// `"manual" | "auto"`; only `manual` is supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DreamCycleMode {
    /// Cycles run only when invoked (`dreamd dream` or `POST /api/v1/dream`).
    #[default]
    Manual,
    /// Parsed so the rejection can name it; `dreamd watch`, `dreamd mcp` and
    /// `dreamd dream` refuse to run with it.
    Auto,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            redaction: true,
            log_level: "info".to_string(),
            dream_cycle_mode: DreamCycleMode::Manual,
            provider: String::new(),
            model: "claude-haiku-4-5".to_string(),
            endpoint: String::new(),
            cost_cap_usd: 0.10,
            lesson_clusters: 1,
            trust: TrustConfig::default(),
        }
    }
}

/// Failure modes for [`load_config`] / [`load_config_from`].
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Malformed TOML or type-mismatch in a present file. Boxed to keep the
    /// enum variant within the 128-byte threshold (`figment::Error` is 208 B).
    #[error("config parse error: {0}")]
    Parse(Box<figment::Error>),
}

impl From<figment::Error> for ConfigError {
    fn from(e: figment::Error) -> Self {
        ConfigError::Parse(Box::new(e))
    }
}

/// Sentence printed when `dream_cycle_mode = "auto"`. An LLM dream cycle is
/// opt-in (`dreamd dream` with a key). It is not this mode.
pub const AUTO_MODE_UNSUPPORTED: &str = "\
dream_cycle_mode = auto is not supported; \
set dream_cycle_mode = \"manual\" in config.toml. \
Cycles run only when you invoke them.";

/// Commented-out template written by `dreamd init` to
/// `<project>/.agent/.dreamd/config.toml`. Every key is commented out, so a
/// fresh file yields the built-in defaults. `docs/configuration.md` quotes it
/// verbatim.
pub const CONFIG_TEMPLATE: &str = "\
# dreamd config — all keys optional. Precedence: this file > ~/.config/dreamd/config.toml > built-in defaults.

# redaction = true              # redact known secret shapes on every append
# log_level = \"info\"            # parsed but unused; logs follow the DREAMD_LOG env var
# dream_cycle_mode = \"manual\"   # \"manual\" | \"auto\" — manual only; auto is rejected
# lesson_clusters = 1           # promoted clusters that get a lesson each cycle, 1 to 64

# --- LLM keys: read by the dream cycle ---
# provider = \"\"                 # \"anthropic\" | \"openai\"; empty infers from model
# model = \"claude-haiku-4-5\"    # model id
# endpoint = \"\"                 # base URL override; empty uses the provider default
# cost_cap_usd = 0.10           # hard per-cycle spend cap, enforced before the model call

# --- Opt-in review of lessons (DMD-129); off by default ---
# [trust]
# review = \"off\"                # \"off\" | \"on\"; on holds a lesson below review_min for review
# review_min = \"legacy\"         # lowest trust label promoted while the review is on
";

/// User-config path on this platform (Linux/macOS XDG, Windows Roaming).
/// `None` if the platform has no resolvable config dir.
///
/// In this crate's unit tests it is always `None` (DMD-72, lcl DRM-159):
/// the tests that append through the router or the in-process store load a
/// config on every append, and must not read the user-level `config.toml` of
/// whoever runs `cargo test`. A developer whose own config turns redaction
/// off would otherwise see them fail. Tests that need a user file pass it to
/// [`load_config_from`]. Release builds and the binary's integration tests
/// are not compiled with `cfg(test)`, so they resolve the path as before.
#[cfg(not(test))]
fn user_config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("dreamd").join("config.toml"))
}

#[cfg(test)]
fn user_config_path() -> Option<PathBuf> {
    None
}

/// Load layered config for a project. User path is resolved from
/// [`dirs::config_dir`]; project path is `<project>/.agent/.dreamd/config.toml`.
pub fn load_config(project_root: &Path) -> Result<Config, ConfigError> {
    let user = user_config_path();
    let project = project_root
        .join(".agent")
        .join(".dreamd")
        .join("config.toml");
    load_config_from(user.as_deref(), &project)
}

/// Loader with explicit paths. Production callers go through [`load_config`];
/// tests use this to avoid the global `dirs::config_dir` lookup, which is
/// racy under cargo's multi-threaded test runner.
pub fn load_config_from(
    user_path: Option<&Path>,
    project_path: &Path,
) -> Result<Config, ConfigError> {
    let mut fig = Figment::new().merge(Serialized::defaults(Config::default()));
    // path.exists() guards keep behavior independent of the figment minor
    // version's "missing file" semantics — missing-is-empty is this loader's
    // contract, not a figment internal to depend on.
    if let Some(p) = user_path {
        if p.exists() {
            fig = fig.merge(Toml::file(p));
        }
    }
    if project_path.exists() {
        fig = fig.merge(Toml::file(project_path));
    }
    fig.extract().map_err(ConfigError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn lesson_clusters_defaults_to_one_and_is_held_to_its_range() {
        let tmp = tempdir().unwrap();
        let project_path = tmp.path().join("project.toml");
        assert_eq!(
            load_config_from(None, &project_path)
                .unwrap()
                .lesson_cluster_limit(),
            1
        );
        for (value, limit) in [(0, 1), (5, 5), (64, 64), (500, MAX_LESSON_CLUSTERS)] {
            fs::write(&project_path, format!("lesson_clusters = {value}\n")).unwrap();
            let cfg = load_config_from(None, &project_path).unwrap();
            assert_eq!(cfg.lesson_clusters, value);
            assert_eq!(
                cfg.lesson_cluster_limit(),
                limit,
                "lesson_clusters = {value}"
            );
        }
    }

    #[test]
    fn unit_tests_never_read_the_runners_user_config() {
        // DMD-72: `load_config` in a unit test sees no user-level file, so a
        // project with no config of its own gets the defaults, whatever the
        // runner's `$XDG_CONFIG_HOME/dreamd/config.toml` says.
        assert_eq!(user_config_path(), None);
        let tmp = tempdir().unwrap();
        let cfg = load_config(tmp.path()).unwrap();
        assert!(cfg.redaction, "default redaction, not the runner's");
    }

    #[test]
    fn precedence_project_overrides_user_overrides_default() {
        let tmp = tempdir().unwrap();
        let user_path = tmp.path().join("user.toml");
        let project_path = tmp.path().join("project.toml");

        // User sets log_level + redaction. Project sets log_level only.
        // Expectation: log_level comes from project (later merge wins);
        // redaction comes from user (project silent on it);
        // everything else falls through to Default.
        fs::write(&user_path, "log_level = \"warn\"\nredaction = false\n").unwrap();
        fs::write(&project_path, "log_level = \"debug\"\n").unwrap();

        let cfg = load_config_from(Some(&user_path), &project_path).expect("load ok");
        assert_eq!(cfg.log_level, "debug", "project must beat user");
        assert!(
            !cfg.redaction,
            "user must beat default when project is silent"
        );
        assert_eq!(
            cfg.dream_cycle_mode,
            DreamCycleMode::Manual,
            "untouched keys fall through to Default"
        );
        assert_eq!(cfg.cost_cap_usd, 0.10);
    }

    #[test]
    fn fallthrough_to_default_when_both_files_missing() {
        let tmp = tempdir().unwrap();
        let user_path = tmp.path().join("nope-user.toml");
        let project_path = tmp.path().join("nope-project.toml");
        // Files deliberately not created — silent fallthrough must yield Default.
        let cfg = load_config_from(Some(&user_path), &project_path).expect("load ok");
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn commented_template_parses_after_uncommenting_one_key() {
        // A user must be able to uncomment a template key without
        // re-typing it. Flip redaction off to prove the value actually
        // landed (Default is `true`).
        let mut customized = CONFIG_TEMPLATE.replace("# redaction = true", "redaction = false");
        // Sanity-check that the replace hit exactly the expected line.
        assert!(
            customized.contains("\nredaction = false"),
            "template line for redaction did not uncomment cleanly:\n{customized}"
        );
        // Pure template alone (no edit) must also parse — proves the
        // commented form is valid TOML on its own.
        customized.push('\n');

        let tmp = tempdir().unwrap();
        let project_path = tmp.path().join("config.toml");

        // Round 1: fully commented template.
        fs::write(&project_path, CONFIG_TEMPLATE).unwrap();
        let cfg = load_config_from(None, &project_path).expect("template parses");
        assert_eq!(
            cfg,
            Config::default(),
            "fully commented template = defaults"
        );

        // Round 2: one key uncommented and customized.
        fs::write(&project_path, &customized).unwrap();
        let cfg = load_config_from(None, &project_path).expect("uncommented parses");
        assert!(!cfg.redaction, "uncommented key takes effect");
    }

    #[test]
    fn uncommented_endpoint_key_parses() {
        // `endpoint` ships commented like the other LLM keys (AILAB-204);
        // prove an operator can uncomment it verbatim and have the value land.
        let customized = CONFIG_TEMPLATE.replace(
            "# endpoint = \"\"                 #",
            "endpoint = \"https://llm.internal/v1\" #",
        );
        assert!(
            customized.contains("\nendpoint = \"https://llm.internal/v1\""),
            "template line for endpoint did not uncomment cleanly:\n{customized}"
        );

        let tmp = tempdir().unwrap();
        let project_path = tmp.path().join("config.toml");

        // The fully commented template must still yield the default: empty,
        // i.e. "use the provider's own base URL".
        fs::write(&project_path, CONFIG_TEMPLATE).unwrap();
        let cfg = load_config_from(None, &project_path).expect("template parses");
        assert_eq!(cfg.endpoint, "", "commented endpoint = provider default");

        fs::write(&project_path, &customized).unwrap();
        let cfg = load_config_from(None, &project_path).expect("uncommented parses");
        assert_eq!(cfg.endpoint, "https://llm.internal/v1");
    }

    #[test]
    fn trust_review_defaults_off_and_reads_its_threshold() {
        let tmp = tempdir().unwrap();
        let project_path = tmp.path().join("config.toml");
        let cfg = load_config_from(None, &project_path).unwrap();
        assert!(!cfg.trust.review_on());
        assert_eq!(cfg.trust.review_min.0, crate::labels::Label::Legacy);

        fs::write(
            &project_path,
            "[trust]\nreview = \"on\"\nreview_min = \"registered_client\"\n",
        )
        .unwrap();
        let cfg = load_config_from(None, &project_path).unwrap();
        assert!(cfg.trust.review_on());
        assert_eq!(
            cfg.trust.review_min.0,
            crate::labels::Label::RegisteredClient
        );
    }

    #[test]
    fn an_unknown_review_label_is_a_config_error_that_names_it() {
        let tmp = tempdir().unwrap();
        let project_path = tmp.path().join("config.toml");
        fs::write(&project_path, "[trust]\nreview_min = \"trusted\"\n").unwrap();
        let err = load_config_from(None, &project_path).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("unknown label \"trusted\""), "{text}");
        assert!(text.contains("local_unverified"), "{text}");

        fs::write(&project_path, "[trust]\nreview = \"maybe\"\n").unwrap();
        assert!(load_config_from(None, &project_path).is_err());
    }

    #[test]
    fn the_template_trust_lines_uncomment_cleanly() {
        let customized = CONFIG_TEMPLATE
            .replace("# [trust]", "[trust]")
            .replace("# review = \"off\"  ", "review = \"on\"   ");
        let tmp = tempdir().unwrap();
        let project_path = tmp.path().join("config.toml");
        fs::write(&project_path, &customized).unwrap();
        let cfg = load_config_from(None, &project_path).expect("parses");
        assert!(cfg.trust.review_on(), "{customized}");
    }

    #[test]
    fn malformed_toml_returns_err_does_not_panic() {
        let tmp = tempdir().unwrap();
        let project_path = tmp.path().join("config.toml");
        // Deliberate garbage — unterminated array, malformed key.
        fs::write(&project_path, "this is = not [valid \"toml\n").unwrap();

        let result = load_config_from(None, &project_path);
        assert!(
            matches!(result, Err(ConfigError::Parse(_))),
            "expected Err(ConfigError::Parse), got {result:?}"
        );
    }
}

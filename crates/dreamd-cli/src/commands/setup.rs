//! `dreamd setup` — the front door: scaffold `.agent/`, then print the harness
//! wiring next steps (AILAB-549).
//!
//! The scaffold is [`super::init::run`] verbatim, so `dreamd init` stdout stays
//! byte-locked against `tests/fixtures/init.golden.txt`: setup wraps init's
//! lines with its own header/footer and never rewrites them.
//!
//! The harness MCP config is merged by [`super::setup_mcp`], which keeps a
//! compatible `dreamd` entry and refuses a conflicting one without `--force`.
//! On a TTY without `--yes`, [`run`] first walks the AILAB-551 wizard prompts;
//! off a TTY it refuses rather than silently defaulting, in the same words as
//! `dreamd reset`.
//!
//! A real run closes with the fixed-copy success card. Everything it claims is
//! observed, not assumed: `wired` lists the labels `apply_mcp` actually wrote,
//! and `daemon` reports a liveness probe of the daemon's own listener (the
//! socket on Unix, the loopback address in `server.json` elsewhere). A
//! `--dry-run` prints the plan and the next-steps list instead — a plan is not
//! a completed setup.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use const_format::concatcp;
use dreamd_core::{AgentRoot, DaemonHome, GITIGNORE_SNIPPET};

use super::init::{self, find_project_root, InitError, InitOutcome};
use super::setup_hook;
use super::setup_mcp::{self, Action, McpError, TargetPlan};

/// Floating-pin MCP server block printed as copy-paste guidance. `npx -y`
/// re-resolves the `latest` dist-tag on each spawn — never hard-pin here
/// (AGENTS.md `npm-dreamd-mcp-unscoped`).
const MCP_BLOCK: &str = r#"{"mcpServers":{"dreamd":{"command":"npx","args":["-y","dreamd-mcp"]}}}"#;

/// The line before the MCP block when setup has no project-level config for
/// the harness (`--harness none`, LP-INSTALL-09).
const GLOBAL_CONFIG_LINE: &str = "That config is global, so the block names this project's root:";

/// The copy-paste MCP block for `harness`. A harness with a project-level
/// config (`.mcp.json`, `.cursor/mcp.json`) gets [`MCP_BLOCK`]. Every other
/// harness (`--harness none`: Cline and the rest) reads a global config, so the
/// server would start outside the project and answer "not set up": that block
/// names the root with `--project-root`, JSON-escaped.
fn mcp_block(harness: Harness, project_root: &Path) -> String {
    if !harness.config_targets().is_empty() {
        return MCP_BLOCK.to_string();
    }
    let root = serde_json::to_string(&*project_root.to_string_lossy())
        .expect("a string always serializes");
    format!(
        r#"{{"mcpServers":{{"dreamd":{{"command":"npx","args":["-y","dreamd-mcp","--project-root",{root}]}}}}}}"#
    )
}

/// Left margin of every success-card row.
const CARD_GUTTER: &str = "  ";
/// Column every card value starts at, gutter included — the one number the
/// card's shape is defined by. A test recomputes it from the rendered rows, so
/// a longer label can never quietly knock one value out of the column.
const CARD_VALUE_COLUMN: usize = 15;
/// Width of the label field that lands values on [`CARD_VALUE_COLUMN`]. Wide
/// enough that `scaffolded` (the longest label) still leaves a visible gap.
const CARD_LABEL_WIDTH: usize = CARD_VALUE_COLUMN - CARD_GUTTER.len();

/// How many times to re-probe the daemon after spawning it, and how long to
/// wait between probes — ~2s worst case before the card gives up and reports
/// `not running`.
const WATCH_PROBE_ATTEMPTS: u32 = 20;
const WATCH_PROBE_INTERVAL: Duration = Duration::from_millis(100);

/// Which harness(es) to wire up — i.e. which MCP config files get the
/// `mcpServers.dreamd` block.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Harness {
    Claude,
    Cursor,
    Both,
    None,
}

impl Harness {
    /// The MCP config files this harness reads at `scope`, as messages name
    /// them. Empty for [`Harness::None`].
    pub(crate) fn targets_at(self, scope: Scope) -> &'static [&'static str] {
        match scope {
            Scope::Project => self.config_targets(),
            Scope::User => match self {
                Self::Claude => &[CLAUDE_USER_CONFIG],
                Self::Cursor => &[CURSOR_USER_CONFIG],
                Self::Both => &[CLAUDE_USER_CONFIG, CURSOR_USER_CONFIG],
                Self::None => &[],
            },
        }
    }

    /// Project-relative MCP config files this harness reads (adapter READMEs),
    /// what `--scope project` writes. Empty for [`Harness::None`].
    pub(crate) fn config_targets(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &[".mcp.json"],
            Self::Cursor => &[".cursor/mcp.json"],
            Self::Both => &[".mcp.json", ".cursor/mcp.json"],
            Self::None => &[],
        }
    }

    /// Product name to say out loud in the success card. The flag values are
    /// lowercase identifiers; the card talks to a person.
    fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Cursor => "Cursor",
            Self::Both => "Claude Code and Cursor",
            // Unreachable from the wired card (no targets means nothing wired),
            // but the mapping stays total rather than panicking.
            Self::None => "your harness",
        }
    }
}

impl std::fmt::Display for Harness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Claude => "claude",
            Self::Cursor => "cursor",
            Self::Both => "both",
            Self::None => "none",
        };
        f.write_str(s)
    }
}

/// Where setup writes the harness MCP config and the Claude Code habit block
/// (DMD-73).
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Scope {
    /// Once per user: `~/.claude.json`, `~/.cursor/mcp.json` and
    /// `~/.claude/CLAUDE.md`. Every folder with a store gets dreamd, and a
    /// repo cleanup cannot disconnect it. A folder with no store answers "not
    /// set up". The default.
    #[default]
    User,
    /// In the project, as before 1.5.0: `.mcp.json`, `.cursor/mcp.json`, and
    /// the block in `AGENTS.md` or `CLAUDE.md`. For a team that commits them.
    Project,
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::User => "user",
            Self::Project => "project",
        })
    }
}

/// The user-level MCP configs, as every message names them (DMD-73).
const CLAUDE_USER_CONFIG: &str = "~/.claude.json";
const CURSOR_USER_CONFIG: &str = "~/.cursor/mcp.json";
/// The user-level Claude Code memory file that carries the habit block.
const CLAUDE_USER_MD: &str = "~/.claude/CLAUDE.md";

/// `~/x` under `home`.
fn under_home(home: &Path, tilde: &str) -> PathBuf {
    home.join(tilde.trim_start_matches("~/"))
}

/// One MCP config file setup wires: its label and where it is.
struct McpTarget {
    label: &'static str,
    path: PathBuf,
    /// Keep every other byte of an existing file (user-level configs).
    keep_bytes: bool,
}

// In dreamd-core so the daemon client's version-mismatch sentence can name the
// launcher's commands too (BZR-1531).
pub use dreamd_core::launcher::Launcher;

/// Failure modes for `dreamd setup`. Mirrors [`InitError`] so the exit-code
/// contract (`2` usage / `1` runtime) is unchanged from `dreamd init`.
#[derive(Debug)]
pub enum SetupError {
    /// No project root above `cwd` (no `.git/`, `Cargo.toml`, `package.json`
    /// or `pyproject.toml`); `cli.rs` maps this to exit code 2.
    NoProjectRoot,
    /// The project root's `.agent/` would be the daemon home (DRM-101); the
    /// message is already on stderr and nothing was written. Exit code 2.
    DaemonHome,
    /// No TTY to prompt on and no `--yes`. Refusing beats silently accepting
    /// defaults that write files; `cli.rs` maps this to `2`.
    NotATty,
    /// Writing output, scaffolding the store or registering it failed;
    /// `cli.rs` maps this to exit code 1.
    Io(std::io::Error),
    /// The harness MCP config could not be written (conflict without `--force`,
    /// malformed existing JSON, or an unwritable path). Details are already on
    /// stderr; `cli.rs` maps this to exit code 1.
    Mcp(McpError),
}

impl From<std::io::Error> for SetupError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<InitError> for SetupError {
    fn from(e: InitError) -> Self {
        match e {
            InitError::NoProjectRoot => Self::NoProjectRoot,
            InitError::DaemonHome => Self::DaemonHome,
            InitError::Io(e) => Self::Io(e),
        }
    }
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoProjectRoot => write!(f, "no project root"),
            Self::DaemonHome => write!(f, "the project's store would be the daemon home"),
            // Byte-identical to `ResetError::NotATty` on purpose — one refusal
            // vocabulary across commands. A test pins the pair.
            Self::NotATty => std::fmt::Display::fmt(&super::confirm::ConfirmError::NotATty, f),
            Self::Io(e) => write!(f, "{e}"),
            Self::Mcp(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SetupError {}

/// Which prompts to run. A flag the user typed on the command line wins over
/// its prompt — detected via `ValueSource::CommandLine`, never by comparing
/// against clap defaults.
#[derive(Debug, Clone, Copy, Default)]
pub struct Interactive {
    pub ask_harness: bool,
    pub ask_watch: bool,
}

/// Everything [`run`] needs, injected by the caller. `cli.rs` resolves the real
/// home-derived daemon path; tests pass temp dirs.
///
/// Every field is `Copy`, so [`run`] can rebuild the request with the
/// post-prompt harness/watch values via struct-update syntax instead of
/// mutating through the shared reference.
pub struct SetupRequest<'a> {
    /// Directory the command was invoked from; the project root is resolved by
    /// walking up from here (same sentinels as `dreamd init`).
    pub cwd: &'a Path,
    /// Daemon home (normally `~/.agent`) holding `registry.toml`.
    pub daemon_home: &'a Path,
    pub harness: Harness,
    /// `--scope`: user-level files (the default) or project files (DMD-73).
    pub scope: Scope,
    /// The user's home, where `--scope user` writes. `cli.rs` passes the real
    /// one; tests pass a temp dir.
    pub user_home: &'a Path,
    /// `false` when `--no-write-mcp` was given.
    pub write_mcp: bool,
    /// `--force`: replace an incompatible `mcpServers.dreamd` entry. Never
    /// overrides a JSON parse failure.
    pub force: bool,
    /// `--start-watch` was requested: spawn `dreamd watch` in the background
    /// after wiring, then report what the liveness probe actually finds. Never
    /// honoured under `dry_run`.
    pub start_watch: bool,
    /// Print the plan without writing anything.
    pub dry_run: bool,
    /// `--yes`: accept the flag values as given and never touch stdin.
    pub yes: bool,
    /// Which prompts remain after the explicitly-typed flags claim their own.
    /// Ignored when `yes` is set.
    pub interactive: Interactive,
    /// How dreamd was launched, which decides the command every hint names.
    /// `cli.rs` reads it from `DREAMD_LAUNCHER`.
    pub launcher: Launcher,
    /// `false` with `--no-capture-hook`: do not install the Claude Code
    /// capture hook (DMD-105). Only Claude Code harnesses get one.
    pub capture_hook: bool,
}

/// `dreamd setup` entry point. Order: resolve project root → prompt (TTY, no
/// `--yes`) → echo the resolved plan → scaffold (or print the dry-run plan) →
/// next steps.
pub fn run(
    req: &SetupRequest<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), SetupError> {
    let project_root = match find_project_root(req.cwd) {
        Some(r) => r,
        None => {
            writeln!(
                err,
                "dreamd: error \u{2014} no project root found. Run from inside a project directory (must contain .git/, Cargo.toml, package.json, or pyproject.toml). If this is a new folder, run `git init` first."
            )?;
            return Err(SetupError::NoProjectRoot);
        }
    };

    // DRM-101: before the prompt, the plan and any write.
    if dreamd_core::layout::same_dir(&project_root.join(".agent"), req.daemon_home) {
        writeln!(
            err,
            "dreamd: error \u{2014} {}",
            init::daemon_home_refusal(&project_root, req.daemon_home)
        )?;
        return Err(SetupError::DaemonHome);
    }

    writeln!(
        out,
        "dreamd setup \u{2014} project root: {}",
        project_root.display()
    )?;

    // The answers the run actually uses. `--yes` keeps the flag values verbatim
    // and never reaches a `read_line`; the prompts only ever narrow these two.
    let mut harness = req.harness;
    let mut start_watch = req.start_watch;

    // `--dry-run` prints the plan for the flags as given and writes nothing,
    // so it asks no questions and needs neither a TTY nor `--yes` (DMD-89).
    if !req.yes && !req.dry_run {
        if !std::io::stdin().is_terminal() {
            // Same line as `dreamd reset` — refusing beats writing files off a
            // pipe with answers nobody gave.
            writeln!(err, "error: {}", super::confirm::ConfirmError::NotATty)?;
            return Err(SetupError::NotATty);
        }
        {
            let stdin = std::io::stdin();
            let mut input = stdin.lock();
            // The prompts go to stderr (as `dreamd reset` does), so the header
            // line above has to be pushed out of stdout's buffer first —
            // otherwise under `dreamd setup > log.txt` the question appears on
            // screen with no context, and the context lands in the file after
            // the run. Flushing here orders the two streams as the user reads
            // them.
            out.flush()?;
            if req.interactive.ask_harness {
                harness = prompt_harness_at(req.scope, &mut input, err)?;
            }
            if req.interactive.ask_watch {
                start_watch = prompt_start_watch(&mut input, err)?;
            }
        }
    }

    // Rebind with the post-prompt answers so every downstream step (MCP
    // targets, dry-run plan, next steps) reads one settled request.
    let settled = SetupRequest {
        harness,
        start_watch,
        ..*req
    };
    let req = &settled;

    writeln!(out, "harness: {}", req.harness)?;
    writeln!(out, "scope: {}", req.scope)?;

    if req.dry_run {
        let agent_dir = AgentRoot::new(&project_root).agent_dir();
        if agent_dir.exists() {
            writeln!(
                out,
                "dry-run: {} already exists \u{2014} scaffold would be skipped",
                agent_dir.display()
            )?;
            writeln!(
                out,
                "dry-run: would register the project in {} if it is not already there",
                DaemonHome::new(req.daemon_home).registry_toml().display()
            )?;
        } else {
            writeln!(out, "dry-run: would scaffold {}", agent_dir.display())?;
            writeln!(
                out,
                "dry-run: would register the project in {}",
                DaemonHome::new(req.daemon_home).registry_toml().display()
            )?;
        }
        plan_mcp(req, &project_root, out, err)?;
        write_habit_plan(req, &project_root, out)?;
        write_hook_plan(req, &project_root, out, err)?;
        writeln!(out, "dry-run: no changes made")?;
        // A dry run is a plan, not a completed setup — the success card would
        // be a lie here, so the plan keeps the next-steps list.
        write_next_steps(req, &project_root, out)?;
    } else {
        // DRM-158: read and classify every MCP target before the scaffold, so
        // a refusal writes nothing. `init::run` touches neither MCP file, so
        // the plan is still exact when it is applied below.
        let wiring = plan_mcp(req, &project_root, out, err)?;
        // Reuse init verbatim (non-quiet): the scaffold lines and the first-run
        // privacy disclosure are exactly what a first-run user needs to see.
        let init_outcome = init::run(req.cwd, &DaemonHome::new(req.daemon_home), false, out, err)?;
        let wired = apply_mcp(&wiring, out, err)?;
        let habits = install_habit(&project_root, req.harness, req.scope, req.user_home)?;
        let hook = install_hook(req, &project_root, err)?;
        // After the config is on disk, and before `watch` takes the log: a
        // sentence typed here is appended through the coordinator, then the
        // card tells them the words to ask next. `--yes` never reads stdin.
        let lesson = if req.yes {
            None
        } else {
            out.flush()?;
            let stdin = std::io::stdin();
            let mut input = stdin.lock();
            match prompt_first_lesson(&mut input, err)? {
                Some(sentence) => {
                    match record_first_lesson(
                        &project_root,
                        req.daemon_home,
                        &sentence,
                        req.launcher,
                    ) {
                        Ok(recorded) => Some(recorded),
                        Err(e) => {
                            writeln!(
                            err,
                            "dreamd: could not store that sentence ({e}) — setup is otherwise complete."
                        )?;
                            None
                        }
                    }
                }
                None => None,
            }
        };
        let daemon = start_watch_and_probe(req, &project_root, err)?;
        report_doctor(req.cwd, req.launcher, out)?;
        let home = DaemonHome::new(req.daemon_home);
        // Once per daemon home. A second project, and a rerun of this one,
        // keep the source line and do not ask again.
        let ask_star = !star_already_asked(&home);
        // DRM-100: name the commit while git has no commit of the log. A git
        // error prints no line; doctor's `memory_in_git:` reports it.
        let commit = matches!(
            dreamd_core::autobiography::log_git_state(&project_root),
            Ok(dreamd_core::autobiography::LogGitState::NotCommitted)
        )
        .then(|| dreamd_core::autobiography::commit_store_command(&project_root));
        let card = Card {
            init: init_outcome,
            wired: &wired,
            habits: &habits,
            hook,
            harness: req.harness,
            scope: req.scope,
            project_root: &project_root,
            daemon_live: daemon.live,
            started_daemon: daemon.started,
            lesson: lesson.as_ref(),
            launcher: req.launcher,
            ask_star,
            commit: commit.as_deref(),
        };
        write_card_and_mark(&card, out, &home)?;
    }

    Ok(())
}

/// The wizard's harness default. Deliberately not the clap default
/// (`Harness::Both`): a user at a prompt is answering for the agent in front of
/// them, while a scripted `--yes` run wants both configs wired.
const HARNESS_PROMPT_DEFAULT: Harness = Harness::Claude;

/// Stand-in for a line that could not be read at all. No `parse_*` accepts it, so an
/// unreadable answer walks the ordinary re-ask-then-default path instead of
/// ending the run. The leading NUL keeps it out of anything a user could type.
const UNREADABLE_ANSWER: &str = "\u{0}<unreadable>";

/// Read one line, trimmed. Infallible by design — the module's contract is
/// re-ask once, then default, never fail:
///
/// * `Ok(0)` is EOF (closed stdin) and yields `""`, which every caller reads as
///   "take the default" — never as "ask again".
/// * `Err` yields [`UNREADABLE_ANSWER`], which no parser accepts. `read_line`
///   returns `ErrorKind::InvalidData` for non-UTF-8 bytes, so a stray `0xFF`
///   pasted at the prompt must not abort a front-door install with exit 1; a
///   genuine stdin I/O failure degrades the same way, to the default.
fn read_answer(input: &mut dyn BufRead) -> String {
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(_) => line.trim().to_string(),
        Err(_) => UNREADABLE_ANSWER.to_string(),
    }
}

/// Prompts are written to stderr, never stdout — the TTY gate only checks
/// *stdin*, so under `dreamd setup > log.txt` on a terminal a stdout prompt
/// would render nothing while `read_line` blocked, and the question would end
/// up in the file. `dreamd reset` prompts on stderr for the same reason.
fn write_harness_prompt(err: &mut dyn Write, scope: Scope) -> std::io::Result<()> {
    let (claude, cursor) = match scope {
        Scope::Project => (".mcp.json", ".cursor/mcp.json"),
        Scope::User => (CLAUDE_USER_CONFIG, CURSOR_USER_CONFIG),
    };
    writeln!(err)?;
    writeln!(err, "  Which coding agent are you wiring up?")?;
    writeln!(err, "    1) Claude Code        \u{2192} {claude}")?;
    writeln!(err, "    2) Cursor             \u{2192} {cursor}")?;
    writeln!(err, "    3) Both")?;
    writeln!(err, "    4) Skip \u{2014} I'll wire it myself")?;
    // No newline: the cursor sits after the colon, where the user types.
    write!(err, "  [1-4, default 1]: ")?;
    err.flush()
}

fn parse_harness_answer(answer: &str) -> Option<Harness> {
    match answer {
        "" => Some(HARNESS_PROMPT_DEFAULT),
        "1" => Some(Harness::Claude),
        "2" => Some(Harness::Cursor),
        "3" => Some(Harness::Both),
        "4" => Some(Harness::None),
        _ => None,
    }
}

/// Ask which harness to wire. Re-asks exactly once on unparseable input, then
/// takes the default rather than looping — a wizard that cannot
/// be escaped is worse than one that guesses.
#[cfg(test)]
pub(crate) fn prompt_harness(
    input: &mut dyn BufRead,
    err: &mut dyn Write,
) -> std::io::Result<Harness> {
    prompt_harness_at(Scope::Project, input, err)
}

/// [`prompt_harness`], naming the files `scope` writes (DMD-73).
pub(crate) fn prompt_harness_at(
    scope: Scope,
    input: &mut dyn BufRead,
    err: &mut dyn Write,
) -> std::io::Result<Harness> {
    write_harness_prompt(err, scope)?;
    if let Some(harness) = parse_harness_answer(&read_answer(input)) {
        return Ok(harness);
    }
    write_harness_prompt(err, scope)?;
    Ok(parse_harness_answer(&read_answer(input)).unwrap_or(HARNESS_PROMPT_DEFAULT))
}

/// Written to stderr for the same reason as [`write_harness_prompt`].
fn write_watch_prompt(err: &mut dyn Write) -> std::io::Result<()> {
    writeln!(err)?;
    writeln!(
        err,
        "  Start the shared memory daemon now? It serializes writes across agents."
    )?;
    write!(err, "  [y/N]: ")?;
    err.flush()
}

fn parse_yes_no(answer: &str) -> Option<bool> {
    match answer.to_ascii_lowercase().as_str() {
        // Enter takes the capitalised default in `[y/N]`.
        "" | "n" | "no" => Some(false),
        "y" | "yes" => Some(true),
        _ => None,
    }
}

/// Ask whether to start the daemon. Same one-re-ask-then-default rule as
/// [`prompt_harness`]; the default is "no" to match `[y/N]`.
pub(crate) fn prompt_start_watch(
    input: &mut dyn BufRead,
    err: &mut dyn Write,
) -> std::io::Result<bool> {
    write_watch_prompt(err)?;
    if let Some(answer) = parse_yes_no(&read_answer(input)) {
        return Ok(answer);
    }
    write_watch_prompt(err)?;
    Ok(parse_yes_no(&read_answer(input)).unwrap_or(false))
}

/// What the MCP step will do, decided before anything is written (DRM-158).
enum McpWiring {
    /// `--no-write-mcp` or `--harness none`: the status line to print.
    Skipped(&'static str),
    /// Every target, read and classified. Empty only under `--dry-run`.
    Planned(Vec<TargetPlan>),
}

/// The MCP config files `req` wires, in order.
fn mcp_targets(req: &SetupRequest<'_>, project_root: &Path) -> Vec<McpTarget> {
    req.harness
        .targets_at(req.scope)
        .iter()
        .map(|&label| match req.scope {
            Scope::Project => McpTarget {
                label,
                path: project_root.join(label),
                keep_bytes: false,
            },
            Scope::User => McpTarget {
                label,
                path: under_home(req.user_home, label),
                keep_bytes: true,
            },
        })
        .collect()
}

/// Read and classify every harness config target. Refuses (`Malformed`, or
/// `Conflict` without `--force`) before anything is written: setup calls this
/// before the scaffold, so a refusal writes nothing (DRM-158). Under
/// `--dry-run`, reports the plan, or prints the skip line. Writes nothing.
///
/// `--harness both` is all-or-nothing: every target is read and classified
/// before any of them is written.
fn plan_mcp(
    req: &SetupRequest<'_>,
    project_root: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<McpWiring, SetupError> {
    let targets = mcp_targets(req, project_root);
    let skipped = if !req.write_mcp {
        Some("mcp config: skipped (--no-write-mcp)")
    } else if targets.is_empty() {
        Some("mcp config: skipped (--harness none)")
    } else {
        None
    };
    if let Some(line) = skipped {
        // The real run prints it from `apply_mcp`, after init's lines.
        if req.dry_run {
            writeln!(out, "{line}")?;
        }
        return Ok(McpWiring::Skipped(line));
    }

    let mut plans = Vec::with_capacity(targets.len());
    for target in targets {
        match setup_mcp::plan_at(target.path, target.label, target.keep_bytes) {
            Ok(planned) => plans.push(planned),
            // Unparseable config: refuse before writing anything, even under
            // `--force`.
            Err(e) => return Err(report_mcp_error(e, err)?),
        }
    }

    if req.dry_run {
        for planned in &plans {
            report_dry_run(req, planned, out)?;
        }
        return Ok(McpWiring::Planned(Vec::new()));
    }

    if !req.force {
        let blocker = plans.iter().find_map(|planned| match &planned.action {
            Action::Conflict(reason) => Some(McpError::Conflict {
                label: planned.label,
                reason: reason.clone(),
            }),
            _ => None,
        });
        if let Some(e) = blocker {
            return Err(report_mcp_error(e, err)?);
        }
    }
    Ok(McpWiring::Planned(plans))
}

/// Print the skip line, or write each plan `plan_mcp` made and print its
/// status line. Any refusal already happened in `plan_mcp`, before the
/// scaffold, so it wrote nothing (DRM-158).
///
/// Returns the labels that end up carrying the dreamd block — what the success
/// card reports as `wired`, and what its `Undo:` line names. Empty when wiring
/// was skipped (`--no-write-mcp` / `--harness none`).
fn apply_mcp(
    wiring: &McpWiring,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<Vec<&'static str>, SetupError> {
    let plans = match wiring {
        McpWiring::Skipped(line) => {
            writeln!(out, "{line}")?;
            return Ok(Vec::new());
        }
        McpWiring::Planned(plans) => plans,
    };

    // Everything `plan_mcp` let through gets written: Create, Merge,
    // AlreadyWired (a no-op that leaves the block in place), and — under
    // `--force` — a resolved Conflict. All four leave the file wired.
    let mut wired = Vec::with_capacity(plans.len());
    for planned in plans {
        if let Err(e) = setup_mcp::apply(planned) {
            return Err(report_mcp_error(e, err)?);
        }
        writeln!(out, "mcp config: {}", applied_status(planned))?;
        wired.push(planned.label);
    }
    Ok(wired)
}

/// Explain the refusal on stderr, then hand back the error for the exit code.
fn report_mcp_error(e: McpError, err: &mut dyn Write) -> std::io::Result<SetupError> {
    writeln!(err, "dreamd: error \u{2014} {e}")?;
    match &e {
        McpError::Malformed { .. } => writeln!(
            err,
            "dreamd: nothing was written. Fix or remove the file, then re-run \u{2014} --force cannot override a JSON parse error."
        )?,
        McpError::Conflict { .. } => writeln!(
            err,
            "dreamd: nothing was written. Re-run with --force to replace the \"dreamd\" entry (other MCP servers are preserved)."
        )?,
        McpError::Io { .. } => {}
    }
    Ok(SetupError::Mcp(e))
}

/// Status line for a target that was just written (or deliberately was not).
fn applied_status(planned: &TargetPlan) -> String {
    match &planned.action {
        Action::Create => format!("wrote {}", planned.label),
        Action::Merge => format!("merged into {}", planned.label),
        Action::AlreadyWired => format!("{} already wired \u{2014} no change", planned.label),
        Action::Conflict(reason) => format!(
            "replaced the conflicting \"dreamd\" entry in {} (--force; was: {reason})",
            planned.label
        ),
    }
}

/// Per-target dry-run report: the verdict plus the JSON that would be written.
fn report_dry_run(
    req: &SetupRequest<'_>,
    planned: &TargetPlan,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    match &planned.action {
        Action::Create => writeln!(out, "dry-run: would create {}", planned.label)?,
        Action::Merge => writeln!(out, "dry-run: would merge into {}", planned.label)?,
        Action::AlreadyWired => writeln!(
            out,
            "dry-run: {} already wired \u{2014} no change",
            planned.label
        )?,
        Action::Conflict(reason) => {
            writeln!(
                out,
                "dry-run: CONFLICT: {} \u{2014} {reason}",
                planned.label
            )?;
            if req.force {
                writeln!(out, "dry-run: --force would replace the \"dreamd\" entry")?;
            } else {
                // Nothing would be written here, so do not print a document.
                return writeln!(
                    out,
                    "dry-run: re-run with --force to replace the \"dreamd\" entry"
                );
            }
        }
    }
    if let Some(contents) = &planned.contents {
        write!(out, "{contents}")?;
    }
    Ok(())
}

/// Launch `dreamd watch` in the background. Deliberately not a daemon: the CLI
/// crate forbids `unsafe`, so there is no `setsid` available and the child stays
/// in setup's session. It outlives setup, but a terminal close can SIGHUP it —
/// documented, and the success card reports what is actually live rather than
/// what was hoped for. `dreamd watch` in the foreground remains the supported
/// long-running form.
fn spawn_watch(project_root: &Path) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    std::process::Command::new(exe)
        .arg("watch")
        .current_dir(project_root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    Ok(())
}

/// The daemon socket, resolved exactly the way `status` and `doctor` resolve it
/// (`$DREAMD_SOCK` else the daemon-home socket). Never derived from
/// `req.daemon_home`: under `$DREAMD_SOCK` that would name a path the daemon
/// itself is not listening on, and the card would lie.
#[cfg(unix)]
fn resolve_socket() -> Option<PathBuf> {
    dreamd_core::client::resolve_daemon_socket()
}

/// Off Unix the daemon listens on loopback TCP, not a socket, so there is no
/// socket path to hand `doctor`. Mirrors the `cli::run_doctor` arm.
#[cfg(not(unix))]
fn resolve_socket() -> Option<PathBuf> {
    None
}

/// Liveness probe for the resolved socket — a bounded connect, so an orphan
/// socket file left by a `SIGKILL` reports dead instead of hanging.
#[cfg(unix)]
fn socket_is_live(path: &Path) -> bool {
    dreamd_core::server::is_daemon_socket_live(path)
}

/// Is a daemon listening right now? One resolve, one probe, no waiting. On
/// Unix the probe is the socket from `resolve_socket`, so `daemon_home` is
/// unused (see that function for why it never derives the path from it).
#[cfg(unix)]
fn daemon_is_live(_daemon_home: &Path) -> bool {
    resolve_socket().is_some_and(|path| socket_is_live(&path))
}

/// Is a daemon listening right now? Off Unix, a bounded connect to the
/// loopback address `watch` published in `daemon_home`'s `server.json` — the
/// same probe `open_daemon_store` uses. A stale `server.json` left by a killed
/// daemon fails the connect and reads as not live.
#[cfg(not(unix))]
fn daemon_is_live(daemon_home: &Path) -> bool {
    dreamd_core::daemon_client::tcp_daemon_is_live(&DaemonHome::new(daemon_home).server_json())
}

/// The line `start_watch_and_probe` prints when the background spawn fails.
/// Pure, so the command it names is testable.
fn watch_spawn_failed_line(launcher: Launcher, e: &std::io::Error) -> String {
    format!(
        "dreamd: could not start the daemon in the background ({e}) \u{2014} run `{}` yourself.",
        launcher.command("watch")
    )
}

/// What [`start_watch_and_probe`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DaemonState {
    /// A daemon accepted a connection.
    live: bool,
    /// This run spawned `dreamd watch`. True even when the probe has not seen
    /// it bind yet: the process exists, so Undo has to name stopping it.
    started: bool,
}

/// Start the daemon when asked, then report whether one is actually listening.
///
/// The card reports the probe, not the request: a spawn that failed, a daemon
/// that has not bound yet, and a daemon someone else started all read the same
/// way to the user, because all three are answered by the same question — is
/// a daemon accepting connections?
fn start_watch_and_probe(
    req: &SetupRequest<'_>,
    project_root: &Path,
    err: &mut dyn Write,
) -> std::io::Result<DaemonState> {
    let not_started = |live| DaemonState {
        live,
        started: false,
    };
    if !req.start_watch {
        // No spawn: a daemon may already be up from an earlier session, so ask
        // once rather than assuming it is down.
        return Ok(not_started(daemon_is_live(req.daemon_home)));
    }

    if daemon_is_live(req.daemon_home) {
        // A daemon is already up. A second `dreamd watch` would lose to it
        // (on Unix, `bind_api_socket` fails with `AlreadyBound`) and exit 1
        // into fully nulled stdio — a guaranteed-doomed process nobody would
        // ever see. Report the daemon that is actually up instead. This run
        // did not start it, so Undo leaves it alone.
        return Ok(not_started(true));
    }

    if let Err(e) = spawn_watch(project_root) {
        // Advisory only. The scaffold and the MCP wiring already succeeded, and
        // the card will honestly say `not running`.
        writeln!(err, "{}", watch_spawn_failed_line(req.launcher, &e))?;
        return Ok(not_started(daemon_is_live(req.daemon_home)));
    }

    // The child has to bind before it is live; poll instead of guessing a
    // single sleep, and return on the first success.
    for _ in 0..WATCH_PROBE_ATTEMPTS {
        std::thread::sleep(WATCH_PROBE_INTERVAL);
        if daemon_is_live(req.daemon_home) {
            return Ok(DaemonState {
                live: true,
                started: true,
            });
        }
    }
    Ok(DaemonState {
        live: false,
        started: true,
    })
}

/// Advisory `doctor` pass: one verdict line, never an exit code, never a
/// mutation. Because it is advisory only, every way this can fail — no config,
/// no discoverable store, doctor itself erroring — skips the beat instead of
/// failing a setup whose real work is already done.
///
/// Doctor's own report is long enough to bury the success card, so it is
/// captured and summarised rather than printed.
fn report_doctor(cwd: &Path, launcher: Launcher, out: &mut dyn Write) -> std::io::Result<()> {
    let Ok(config) = dreamd_core::config::load_config(cwd) else {
        return Ok(());
    };
    let Ok(agent_root) = AgentRoot::discover(cwd) else {
        return Ok(());
    };
    let skip = dreamd_core::autobiography::read_last_skip(&agent_root);
    let socket = resolve_socket();
    let now_sec = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let mut report = Vec::new();
    let mut report_err = Vec::new();
    let all_ok = super::doctor::run(
        &config,
        &agent_root,
        skip.as_ref(),
        socket.as_deref(),
        // init::run parsed the registry under its lock before this beat; an
        // unparseable registry fails setup there.
        None,
        // `repair: false` is load-bearing: a diagnostic beat the user did not
        // ask for must never unlink a socket or rebuild an index.
        super::doctor::DoctorFlags {
            repair: false,
            cluster_health: false,
            provenance: false,
            trust: false,
            allow_empty_log: false,
        },
        now_sec,
        &mut report,
        &mut report_err,
    );
    match all_ok {
        Ok(true) => writeln!(out, "doctor: all checks passed"),
        Ok(false) => writeln!(
            out,
            "doctor: warnings found \u{2014} run `{}` for detail",
            launcher.command("doctor")
        ),
        // A diagnostic that cannot run is not a setup failure.
        Err(_) => Ok(()),
    }
}

/// One `label   value` row of the success card. The label sits in a fixed-width
/// field so every value lands on [`CARD_VALUE_COLUMN`].
fn write_card_row(out: &mut dyn Write, label: &str, value: &str) -> std::io::Result<()> {
    writeln!(out, "{CARD_GUTTER}{label:<CARD_LABEL_WIDTH$}{value}")
}

/// The registry path as the card shows it: the tilde form `init` prints,
/// whatever the resolved daemon home is.
const REGISTRY_TILDE: &str = "~/.agent/registry.toml";

/// The habit files, relative to the project root.
const CLAUDE_MD: &str = "CLAUDE.md";
const AGENTS_MD: &str = "AGENTS.md";
const CURSOR_RULE: &str = ".cursor/rules/dreamd-recall.mdc";

/// One habit file the success card reports (DRM-153). [`install_habit`]
/// returns them in row order: `AGENTS.md`, then `CLAUDE.md`, then the Cursor
/// rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Habit {
    /// The dreamd block in `AGENTS.md`.
    AgentsBlock,
    /// The dreamd block in `CLAUDE.md`, with no `AGENTS.md` at the root.
    ClaudeBlock,
    /// The dreamd block in a `CLAUDE.md` that does not import the root's
    /// `AGENTS.md`. Claude Code then does not load `AGENTS.md`, and the card
    /// says so ([`NO_IMPORT_NOTE`]).
    ClaudeBlockWithoutImport,
    /// `CLAUDE.md` is setup's one line `@AGENTS.md`.
    ClaudeImport,
    /// This run removed the dreamd block from a `CLAUDE.md` that imports
    /// `AGENTS.md`. The rest of that file is the user's, so it has no Undo.
    ClaudeBlockRemoved,
    /// The always-on Cursor rule.
    CursorRule,
    /// The dreamd block in `~/.claude/CLAUDE.md` (`--scope user`, DMD-73).
    UserClaudeBlock,
}

/// The card's `habit` value for `habit`.
fn habit_row(habit: Habit) -> &'static str {
    match habit {
        Habit::AgentsBlock => concatcp!(AGENTS_MD, "  (dreamd block)"),
        Habit::ClaudeBlock | Habit::ClaudeBlockWithoutImport => {
            concatcp!(CLAUDE_MD, "  (dreamd block)")
        }
        Habit::ClaudeImport => concatcp!(CLAUDE_MD, "  (imports ", AGENTS_MD, ")"),
        Habit::ClaudeBlockRemoved => concatcp!(CLAUDE_MD, "  (dreamd block removed)"),
        Habit::CursorRule => CURSOR_RULE,
        Habit::UserClaudeBlock => concatcp!(CLAUDE_USER_MD, "  (dreamd block)"),
    }
}

/// The card's `Undo:` line for `habit`, if it has one.
fn habit_undo(habit: Habit) -> Option<String> {
    let remove_block = |file: &str| {
        format!("Remove the dreamd block ({CLAUDE_BLOCK_START} to {CLAUDE_BLOCK_END}) from {file}.")
    };
    match habit {
        Habit::AgentsBlock => Some(remove_block(AGENTS_MD)),
        Habit::ClaudeBlock | Habit::ClaudeBlockWithoutImport => Some(remove_block(CLAUDE_MD)),
        Habit::ClaudeImport => Some(format!("Delete {CLAUDE_MD}.")),
        Habit::ClaudeBlockRemoved => None,
        Habit::CursorRule => Some(format!("Delete {CURSOR_RULE}.")),
        Habit::UserClaudeBlock => Some(remove_block(CLAUDE_USER_MD)),
    }
}

/// Austin's D5 ruling (2026-11-20): the note for a `CLAUDE.md` that keeps its
/// block because it does not import the root's `AGENTS.md`.
const NO_IMPORT_NOTE: &str = "CLAUDE.md does not import AGENTS.md, so Claude Code does not load AGENTS.md here. Add a line `@AGENTS.md` to CLAUDE.md to load it.";

/// Left margin of every `Undo:` line, aligned under the `Next:` copy.
const UNDO_INDENT: &str = "        ";

/// Everything the success card reports. Pure data, so the copy is testable
/// without a filesystem or a socket.
struct Card<'a> {
    init: InitOutcome,
    wired: &'a [&'static str],
    habits: &'a [Habit],
    /// The Claude Code capture hook, when this run has one (DMD-105).
    hook: Option<HookRow>,
    harness: Harness,
    /// Where the MCP config and the Claude Code block went (DMD-73).
    scope: Scope,
    /// The root a `--harness none` MCP block names (LP-INSTALL-09).
    project_root: &'a Path,
    daemon_live: bool,
    /// This run spawned `dreamd watch` (DMD-89). Undo then names the command
    /// that stops it, before the line that deletes the store it serves.
    started_daemon: bool,
    lesson: Option<&'a RecordedLesson>,
    launcher: Launcher,
    /// Print the one star line under the source line. The caller sets this
    /// from the daemon home; the card itself does not look at the filesystem.
    ask_star: bool,
    /// The command that commits the store, while git has no commit of the
    /// episodic log (DRM-100). The caller reads git; the card does not.
    commit: Option<&'a str>,
}

/// The Undo line for the registry entry, and for the daemon when this run
/// started one (DMD-89). It sits before the line that deletes `.agent/`, so a
/// reader who follows the lines in order never leaves a daemon serving a
/// deleted store.
///
/// On Unix, `uninstall --keep-caches` stops the `dreamd mcp` and `dreamd
/// watch` processes of this `$HOME`, removes the socket and the registry entry,
/// and leaves the caches. It does not stop processes on Windows, so there the
/// line names stopping the daemon by hand.
fn undo_registry_line(launcher: Launcher, started_daemon: bool) -> String {
    if !started_daemon {
        return format!(
            "Run `{}` to remove the registry entry.",
            launcher.command("init --uninstall-project")
        );
    }
    if cfg!(unix) {
        format!(
            "Run `{}` to stop the daemon setup started and remove the registry entry.",
            launcher.command("uninstall --keep-caches")
        )
    } else {
        format!(
            "Stop the `dreamd watch` setup started (Task Manager), then run `{}` to remove the registry entry.",
            launcher.command("init --uninstall-project")
        )
    }
}

fn write_undo_line(out: &mut dyn Write, line: &str) -> std::io::Result<()> {
    writeln!(out, "{UNDO_INDENT}{line}")
}

/// The success card — fixed copy, printed once, at the end of a real
/// (non-dry-run) setup. Tests assert it whole.
///
/// Pure by construction: everything it reports is in `card`, so the copy is
/// unit-testable without touching a filesystem or a socket. Each row is one
/// thing dreamd owns in this project after the run (the store, the registry
/// entry, the `.gitignore` line, each MCP file, each habit file, the daemon),
/// and a row marks what was already there. `wired` empty means no MCP config
/// was written for the user (`--harness none`, `--no-write-mcp`, or wizard
/// choice 4), which swaps the `wired` rows for the copy-paste MCP block.
///
/// `Undo:` is always printed, because every outcome leaves the project
/// registered. It names deleting `.agent/` only when this run created it.
fn write_success_card(card: &Card<'_>, out: &mut dyn Write) -> std::io::Result<()> {
    let scaffolded = card.init == InitOutcome::Scaffolded;
    let gitignore_lines: Vec<&str> = GITIGNORE_SNIPPET.lines().collect();
    let gitignore_entry = gitignore_lines.join(" ");

    // Blank line first: the card must not run into init's scaffold output.
    writeln!(out)?;
    writeln!(out, "\u{2713} dreamd is set up.")?;
    writeln!(out)?;

    if scaffolded {
        write_card_row(out, "scaffolded", ".agent/")?;
    } else {
        write_card_row(out, "store", ".agent/  (already there)")?;
    }
    if card.init == InitOutcome::AlreadyInitialized {
        write_card_row(
            out,
            "registered",
            &format!("{REGISTRY_TILDE}  (already there)"),
        )?;
    } else {
        write_card_row(out, "registered", REGISTRY_TILDE)?;
    }
    if scaffolded {
        write_card_row(
            out,
            "gitignore",
            &format!(".gitignore  (+ {gitignore_entry})"),
        )?;
    }
    for label in card.wired {
        write_card_row(
            out,
            "wired",
            &format!("{label}  (dreamd \u{2192} npx -y dreamd-mcp)"),
        )?;
    }
    for habit in card.habits {
        write_card_row(out, "habit", habit_row(*habit))?;
    }
    if let Some(hook) = card.hook {
        write_card_row(out, "hook", &hook_row(hook))?;
    }
    let daemon = if card.daemon_live {
        "running".to_string()
    } else {
        format!(
            "not running \u{2014} start it with: {}",
            card.launcher.command("watch")
        )
    };
    write_card_row(out, "daemon", &daemon)?;
    writeln!(out)?;

    if card.scope == Scope::User && !card.wired.is_empty() {
        writeln!(
            out,
            "  Every folder with a .agent/ store now gets dreamd. Elsewhere its tools answer \"not set up\"."
        )?;
        writeln!(out)?;
    }

    if card.habits.contains(&Habit::ClaudeBlockWithoutImport) {
        writeln!(out, "  Note: {NO_IMPORT_NOTE}")?;
        writeln!(out)?;
    }

    if let Some(command) = card.commit {
        writeln!(
            out,
            "  Commit: git has no commit of .agent/ yet, and `git clean -fd` deletes it."
        )?;
        writeln!(out, "          From the project root, run:")?;
        writeln!(out, "          {command}")?;
        writeln!(out)?;
    }

    if card.wired.is_empty() {
        // Same rule as `write_next_steps`: name the files the chosen harness
        // reads, or fall back to a generic phrase when there are none.
        let targets = card.harness.targets_at(card.scope);
        if targets.is_empty() {
            writeln!(
                out,
                "  Next: add the dreamd MCP server to your harness MCP config."
            )?;
            writeln!(out, "        {GLOBAL_CONFIG_LINE}")?;
        } else {
            writeln!(
                out,
                "  Next: add the dreamd MCP server to {}:",
                targets.join(" and ")
            )?;
        }
        writeln!(
            out,
            "          {}",
            mcp_block(card.harness, card.project_root)
        )?;
        writeln!(out, "        then reload your harness and ask your agent:")?;
    } else {
        writeln!(
            out,
            "  Next: reload {}, then ask your agent:",
            card.harness.display_name()
        )?;
    }
    if let Some(lesson) = card.lesson {
        // Their words, not the generic verify sentence: the next search has
        // to share tokens with the line that was just stored.
        writeln!(out, "        {}", lesson.sentence)?;
        writeln!(
            out,
            "        It should quote that sentence and {}.",
            lesson.event_id
        )?;
        writeln!(out, "        You should see it call search_nodes.")?;
        writeln!(
            out,
            "        If the next chat quotes it, reply with that id."
        )?;
    } else {
        // Byte-identical to the "Verify" step of adapters/cursor/README.md —
        // one verify sentence across the docs and the CLI, when setup stored
        // no sentence.
        writeln!(
            out,
            "        \"What has dreamd remembered about this codebase?\""
        )?;
        writeln!(out, "        You should see it call search_nodes.")?;
    }

    writeln!(out)?;
    writeln!(out, "  Undo:")?;
    if !card.wired.is_empty() {
        write_undo_line(
            out,
            &format!(
                "Remove the \"dreamd\" block from {}.",
                card.wired.join(" and ")
            ),
        )?;
    }
    for line in card.habits.iter().filter_map(|habit| habit_undo(*habit)) {
        write_undo_line(out, &line)?;
    }
    if let Some(hook) = card.hook {
        for line in hook_undo(hook) {
            write_undo_line(out, &line)?;
        }
    }
    if scaffolded {
        write_undo_line(
            out,
            &format!(
                "Remove the {} lines from .gitignore.",
                gitignore_lines.join(" and ")
            ),
        )?;
    }
    write_undo_line(out, &undo_registry_line(card.launcher, card.started_daemon))?;
    if scaffolded {
        // D2: only a store this run created is named for deletion. A rerun
        // must never suggest deleting the memory that was already there.
        write_undo_line(out, "Delete .agent/ last: it holds this project's memory.")?;
    }
    if !card.wired.is_empty() {
        write_undo_line(
            out,
            "Re-run with --no-write-mcp to skip the MCP config writes.",
        )?;
    }
    // npx users never pass through GitHub; this is the one place the CLI
    // names where the source lives. The star line is the one ask, and only
    // the first setup that reaches this card for this user prints it.
    writeln!(out)?;
    writeln!(
        out,
        "  Source, docs, issues: https://github.com/botzrDev/dreamd"
    )?;
    if card.ask_star {
        writeln!(out, "{STAR_LINE}")?;
    }
    Ok(())
}

/// The one ask, printed under the source line.
const STAR_LINE: &str = "  A star there helps others find it.";

/// Body of `~/.agent/star-asked`. Presence of the file is the flag; the line
/// says what it is for someone who reads the daemon home.
const STAR_ASKED_BODY: &str = "The setup success card has asked for a GitHub star.\n";

/// Whether this user has already been shown the star line.
///
/// A file at [`DaemonHome::star_asked`] suppresses the ask. So does a path
/// that exists and is not a file: setup leaves that path alone.
fn star_already_asked(home: &DaemonHome) -> bool {
    home.star_asked().exists()
}

/// Record that the star line was shown.
///
/// Called only after the card write succeeds. A failure here is ignored by
/// the caller: the line was already printed, and the next setup asks again.
/// An existing path, file or not, is left as it is.
fn mark_star_asked(home: &DaemonHome) -> std::io::Result<()> {
    let path = home.star_asked();
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    dreamd_core::io::write_atomic(&path, STAR_ASKED_BODY.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Print the card, then record the ask. The marker is written only when the
/// card write returns [`Ok`], so a failed print does not suppress the next one.
fn write_card_and_mark(
    card: &Card<'_>,
    out: &mut dyn Write,
    home: &DaemonHome,
) -> std::io::Result<()> {
    write_success_card(card, out)?;
    if card.ask_star {
        let _ = mark_star_asked(home);
    }
    Ok(())
}

fn write_next_steps(
    req: &SetupRequest<'_>,
    project_root: &Path,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    let targets = req.harness.targets_at(req.scope);
    // Only hand out the copy-paste block when setup did not write the config
    // itself (`--no-write-mcp` / `--harness none`).
    let show_mcp_step = !req.write_mcp || targets.is_empty();

    writeln!(out)?;
    writeln!(out, "next steps:")?;
    writeln!(
        out,
        "  1. start the shared daemon (one serialized writer): {}",
        req.launcher.command("watch")
    )?;
    if req.start_watch {
        // Only reachable under `--dry-run`, which starts nothing by definition;
        // the real path spawns the daemon and the card reports the probe.
        writeln!(
            out,
            "     note: --start-watch would start it \u{2014} dry-run starts nothing"
        )?;
    }
    let verify_step = if show_mcp_step {
        if targets.is_empty() {
            writeln!(
                out,
                "  2. add the dreamd MCP server to your harness MCP config."
            )?;
            writeln!(out, "     {GLOBAL_CONFIG_LINE}")?;
        } else {
            writeln!(
                out,
                "  2. add the dreamd MCP server to {}:",
                targets.join(" and ")
            )?;
        }
        writeln!(out, "       {}", mcp_block(req.harness, project_root))?;
        3
    } else {
        2
    };
    writeln!(
        out,
        "  {verify_step}. reload your harness, then ask your agent to call search_nodes"
    )
}

/// Clustering key for the one sentence `setup` stores. It has the dream-cycle
/// key shape (`[a-z0-9_]` segments joined by `::`) and is fixed so a later
/// search can name it.
const FIRST_LESSON_SKILL: &str = "setup::first_lesson";

/// The Cursor rule `setup` writes. The bytes live in this crate so a crates.io
/// build can compile them. `adapters/cursor/.cursor/rules/dreamd-recall.mdc`
/// is the copy people read; `cursor_rule_matches_adapter` keeps the two equal.
const CURSOR_RECALL_RULE: &str = include_str!("../../assets/dreamd-recall.mdc");

const CLAUDE_BLOCK_START: &str = "<!-- dreamd:start -->";
const CLAUDE_BLOCK_END: &str = "<!-- dreamd:end -->";

/// The habit text both marked blocks share, split at the one phrase that
/// differs (DRM-153 D2), so the other sentences cannot drift apart.
const HABIT_BODY_HEAD: &str = "\
At the start of a task, call `search_nodes` with the user's request as the query.

If a hit overlaps the task, quote one line of its content and its id in the reply. If the search is empty, say nothing about memory.

When the user corrects you or states a decision, call `append_node` with those same words in `content`, `source_harness` set to ";
const HABIT_BODY_TAIL: &str = ", and a `skill_action` of lowercase segments joined by `::`.\n";
/// `CLAUDE.md` is read by Claude Code alone: its reserved value.
const CLAUDE_SOURCE_HARNESS: &str = "\"claude-code\"";
/// `AGENTS.md` is read by every agent that reads the repo.
const AGENTS_SOURCE_HARNESS: &str =
    "the name of the tool you run in, such as \"claude-code\", \"codex\" or \"cursor\"";

/// Body of the marked `CLAUDE.md` block. `source_harness` is Claude Code's
/// reserved value; the Cursor rule names `"cursor"` instead.
const CLAUDE_BLOCK_BODY: &str = concatcp!(HABIT_BODY_HEAD, CLAUDE_SOURCE_HARNESS, HABIT_BODY_TAIL);
/// Body of the marked `AGENTS.md` block (DRM-153): [`CLAUDE_BLOCK_BODY`] with
/// the `source_harness` phrase that fits any agent.
const AGENTS_BLOCK_BODY: &str = concatcp!(HABIT_BODY_HEAD, AGENTS_SOURCE_HARNESS, HABIT_BODY_TAIL);

/// The whole `CLAUDE.md` setup writes beside an `AGENTS.md` (DRM-153).
const IMPORT_LINE: &str = concatcp!("@", AGENTS_MD, "\n");

/// A sentence `setup` stored, and the id the coordinator minted for it.
struct RecordedLesson {
    sentence: String,
    event_id: String,
}

/// `(claude, cursor)` — which habit files this harness owns.
fn habit_targets(harness: Harness) -> (bool, bool) {
    match harness {
        Harness::Claude => (true, false),
        Harness::Cursor => (false, true),
        Harness::Both => (true, true),
        Harness::None => (false, false),
    }
}

fn claude_block() -> String {
    marked_block(CLAUDE_BLOCK_BODY)
}

fn agents_block() -> String {
    marked_block(AGENTS_BLOCK_BODY)
}

fn marked_block(body: &str) -> String {
    format!("{CLAUDE_BLOCK_START}\n{body}{CLAUDE_BLOCK_END}\n")
}

/// Insert or replace the marked `CLAUDE.md` block, leaving every other byte of
/// `existing` in place. A missing file is the empty string.
fn merge_claude_md(existing: &str) -> String {
    merge_block(existing, &claude_block())
}

/// [`merge_claude_md`]'s rule for any marked `block`: replace a marked block
/// in place, or append after one blank line.
fn merge_block(existing: &str, block: &str) -> String {
    if let (Some(start), Some(end)) = (
        existing.find(CLAUDE_BLOCK_START),
        existing.find(CLAUDE_BLOCK_END),
    ) {
        if end >= start {
            let mut after = end + CLAUDE_BLOCK_END.len();
            if existing[after..].starts_with('\n') {
                after += 1;
            }
            let mut out = String::new();
            out.push_str(&existing[..start]);
            out.push_str(block);
            out.push_str(&existing[after..]);
            if !out.ends_with('\n') {
                out.push('\n');
            }
            return out;
        }
    }
    if existing.is_empty() {
        return block.to_string();
    }
    let mut out = existing.to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
    out.push_str(block);
    out
}

/// `text` without its marked dreamd block: the bytes from the start marker
/// through the end marker, the one `\n` after the end marker, and the one
/// blank line [`merge_block`] puts before a block it appends, when that line
/// is there. Every other byte stays. A text with no block is returned as it
/// is.
fn remove_dreamd_block(text: &str) -> String {
    let (Some(start), Some(end)) = (text.find(CLAUDE_BLOCK_START), text.find(CLAUDE_BLOCK_END))
    else {
        return text.to_string();
    };
    if end < start {
        return text.to_string();
    }
    let mut after = end + CLAUDE_BLOCK_END.len();
    if text[after..].starts_with('\n') {
        after += 1;
    }
    let mut before = start;
    if text[..before].ends_with("\n\n") {
        before -= 1;
    }
    format!("{}{}", &text[..before], &text[after..])
}

/// Whether `claude_md` imports the root's `AGENTS.md`: some line, trimmed, is
/// exactly `@AGENTS.md` or `@./AGENTS.md` (DRM-153 D3). A mention inside a
/// sentence or a code span is not an import.
fn imports_agents_md(claude_md: &str) -> bool {
    claude_md
        .lines()
        .map(str::trim)
        .any(|line| line == concatcp!("@", AGENTS_MD) || line == concatcp!("@./", AGENTS_MD))
}

/// What setup does to `AGENTS.md` and `CLAUDE.md` for Claude Code (DRM-153
/// §3.1, and Austin's D5 ruling of 2026-11-20). Pure: [`install_habit`] reads
/// the files and writes the result, and [`write_habit_plan`] prints it.
#[derive(Debug, PartialEq, Eq)]
struct ClaudeHabitPlan {
    /// New `AGENTS.md` bytes, or `None` to leave the file as it is.
    agents_md: Option<String>,
    /// New `CLAUDE.md` bytes, or `None` to leave the file as it is.
    claude_md: Option<String>,
    /// The card's habit rows, in order.
    habits: Vec<Habit>,
    /// The `--dry-run` lines, in order.
    dry_run: Vec<&'static str>,
}

const PLAN_MERGE_AGENTS: &str = concatcp!("dry-run: would merge a dreamd block into ", AGENTS_MD);
const PLAN_MERGE_CLAUDE: &str = concatcp!("dry-run: would merge a dreamd block into ", CLAUDE_MD);
const PLAN_CREATE_IMPORT: &str = concatcp!(
    "dry-run: would create ",
    CLAUDE_MD,
    " with the line @",
    AGENTS_MD
);
const PLAN_REPLACE_WITH_IMPORT: &str = concatcp!(
    "dry-run: would replace ",
    CLAUDE_MD,
    " with the line @",
    AGENTS_MD
);
const PLAN_REMOVE_BLOCK: &str =
    concatcp!("dry-run: would remove the dreamd block from ", CLAUDE_MD);
const PLAN_NO_IMPORT_NOTE: &str = concatcp!("note: ", NO_IMPORT_NOTE);

/// Plan the Claude Code habit from the root's `AGENTS.md` and `CLAUDE.md`
/// (`None`: the file is absent).
///
/// | `AGENTS.md` | `CLAUDE.md` | result |
/// |---|---|---|
/// | absent | any | the block merged into `CLAUDE.md`, as before DRM-153 |
/// | present | absent | the block merged into `AGENTS.md`; `CLAUDE.md` is `@AGENTS.md` |
/// | present | imports it | the block merged into `AGENTS.md`; a block in `CLAUDE.md` is removed |
/// | present | nothing but a block, or only whitespace | as if `CLAUDE.md` were absent (setup's own file) |
/// | present | anything else | the block stays in `CLAUDE.md`, plus the note |
///
/// A file whose bytes would not change gets `None`.
fn plan_claude_habit(agents_md: Option<&str>, claude_md: Option<&str>) -> ClaudeHabitPlan {
    let changed =
        |before: Option<&str>, after: String| (before != Some(after.as_str())).then_some(after);
    let Some(agents) = agents_md else {
        return ClaudeHabitPlan {
            claude_md: changed(claude_md, merge_claude_md(claude_md.unwrap_or(""))),
            agents_md: None,
            habits: vec![Habit::ClaudeBlock],
            dry_run: vec![PLAN_MERGE_CLAUDE],
        };
    };
    let agents_after = changed(Some(agents), merge_block(agents, &agents_block()));
    match claude_md {
        None => ClaudeHabitPlan {
            agents_md: agents_after,
            claude_md: Some(IMPORT_LINE.to_string()),
            habits: vec![Habit::AgentsBlock, Habit::ClaudeImport],
            dry_run: vec![PLAN_MERGE_AGENTS, PLAN_CREATE_IMPORT],
        },
        Some(claude) if imports_agents_md(claude) => {
            let stripped = remove_dreamd_block(claude);
            if stripped != claude {
                ClaudeHabitPlan {
                    agents_md: agents_after,
                    claude_md: Some(stripped),
                    habits: vec![Habit::AgentsBlock, Habit::ClaudeBlockRemoved],
                    dry_run: vec![PLAN_MERGE_AGENTS, PLAN_REMOVE_BLOCK],
                }
            } else {
                // Left alone. Setup's own one-line file keeps its row, so a
                // re-run's card matches the run that created it.
                let mut habits = vec![Habit::AgentsBlock];
                if claude == IMPORT_LINE {
                    habits.push(Habit::ClaudeImport);
                }
                ClaudeHabitPlan {
                    agents_md: agents_after,
                    claude_md: None,
                    habits,
                    dry_run: vec![PLAN_MERGE_AGENTS],
                }
            }
        }
        Some(claude) => {
            let stripped = remove_dreamd_block(claude);
            if stripped.trim().is_empty() {
                // Setup's own file from before DRM-153: nothing but the block.
                // An empty file goes the same way: merged into, it would be
                // exactly that file, and the next run would rewrite it.
                ClaudeHabitPlan {
                    agents_md: agents_after,
                    claude_md: Some(IMPORT_LINE.to_string()),
                    habits: vec![Habit::AgentsBlock, Habit::ClaudeImport],
                    dry_run: vec![PLAN_MERGE_AGENTS, PLAN_REPLACE_WITH_IMPORT],
                }
            } else {
                // The user's own file: it keeps the block, and `AGENTS.md` is
                // not touched (D5, option a).
                ClaudeHabitPlan {
                    agents_md: None,
                    claude_md: changed(Some(claude), merge_claude_md(claude)),
                    habits: vec![Habit::ClaudeBlockWithoutImport],
                    dry_run: vec![PLAN_MERGE_CLAUDE, PLAN_NO_IMPORT_NOTE],
                }
            }
        }
    }
}

/// A habit file's text, or `None` when it is absent.
fn read_habit_file(path: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// [`plan_claude_habit`] for the files at `project_root`.
///
/// A `CLAUDE.md` that is the same file as `AGENTS.md` (one is a link to the
/// other) is planned as if there were no `AGENTS.md`: Claude Code already
/// reads that text, and one merged block serves both names. Planning the two
/// names apart would write `@AGENTS.md` over the shared file.
fn plan_claude_habit_at(project_root: &Path) -> std::io::Result<ClaudeHabitPlan> {
    let agents_path = project_root.join(AGENTS_MD);
    let claude_path = project_root.join(CLAUDE_MD);
    let claude = read_habit_file(&claude_path)?;
    let agents = if claude.is_some() && same_file(&agents_path, &claude_path) {
        None
    } else {
        read_habit_file(&agents_path)?
    };
    Ok(plan_claude_habit(agents.as_deref(), claude.as_deref()))
}

/// Whether `a` and `b` name one file. A path that cannot be resolved names
/// no file.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn write_habit_plan(
    req: &SetupRequest<'_>,
    project_root: &Path,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    let (claude, cursor) = habit_targets(req.harness);
    if claude && req.scope == Scope::User {
        let path = under_home(req.user_home, CLAUDE_USER_MD);
        let line = match user_claude_md(&path)? {
            Some(_) => concatcp!("dry-run: would merge a dreamd block into ", CLAUDE_USER_MD),
            None => concatcp!("dry-run: ", CLAUDE_USER_MD, " already has the dreamd block"),
        };
        writeln!(out, "{line}")?;
    } else if claude {
        for line in plan_claude_habit_at(project_root)?.dry_run {
            writeln!(out, "{line}")?;
        }
    }
    if cursor {
        writeln!(out, "dry-run: would write {CURSOR_RULE}")?;
    }
    Ok(())
}

/// The capture hook on the success card (DMD-105).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HookRow {
    /// The settings file already held exactly this hook.
    already: bool,
    /// This run added [`setup_hook::GITIGNORE_LINE`] to `.gitignore`.
    gitignore_added: bool,
}

/// Whether this run installs the capture hook: a Claude Code harness, and no
/// `--no-capture-hook`. The hook is per project at either scope, because
/// captures go to this project's `.agent/captures/`.
fn wants_hook(req: &SetupRequest<'_>) -> bool {
    req.capture_hook && habit_targets(req.harness).0
}

fn hook_row(hook: HookRow) -> String {
    let what = "(Bash, Edit, MultiEdit, Write \u{2192} dreamd capture)";
    if hook.already {
        format!("{}  {what}  (already there)", setup_hook::SETTINGS_LOCAL)
    } else {
        format!("{}  {what}", setup_hook::SETTINGS_LOCAL)
    }
}

fn hook_undo(hook: HookRow) -> Vec<String> {
    let mut lines = Vec::with_capacity(2);
    if !hook.already {
        lines.push(format!(
            "Remove the PostToolUse hook that runs `{}` from {}.",
            setup_hook::HOOK_MARK,
            setup_hook::SETTINGS_LOCAL
        ));
    }
    if hook.gitignore_added {
        lines.push(format!(
            "Remove the {} line from .gitignore.",
            setup_hook::GITIGNORE_LINE
        ));
    }
    lines
}

/// The skip line when the settings file cannot take the hook. Setup goes on:
/// the hook is an extra, and the user's file is left as it was.
fn hook_skipped_line(reason: &str) -> String {
    format!(
        "capture hook: skipped \u{2014} {reason}. Fix the file and re-run setup, or pass --no-capture-hook."
    )
}

fn write_hook_plan(
    req: &SetupRequest<'_>,
    project_root: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::io::Result<()> {
    if !wants_hook(req) {
        return Ok(());
    }
    match setup_hook::plan_at(project_root, req.launcher) {
        Ok(plan) => {
            let line = match plan.action {
                setup_hook::HookAction::Add => "would add the dreamd capture hook (PostToolUse) to",
                setup_hook::HookAction::Update => "would update the dreamd capture hook command in",
                setup_hook::HookAction::Unchanged => "the capture hook is already in",
            };
            writeln!(out, "dry-run: {line} {}", setup_hook::SETTINGS_LOCAL)?;
            if plan.adds_gitignore_line() {
                writeln!(
                    out,
                    "dry-run: would add {} to .gitignore",
                    setup_hook::GITIGNORE_LINE
                )?;
            }
        }
        Err(reason) => writeln!(err, "{}", hook_skipped_line(&reason))?,
    }
    Ok(())
}

/// Merge the capture hook into `.claude/settings.local.json` (DMD-105).
fn install_hook(
    req: &SetupRequest<'_>,
    project_root: &Path,
    err: &mut dyn Write,
) -> std::io::Result<Option<HookRow>> {
    if !wants_hook(req) {
        return Ok(None);
    }
    let plan = match setup_hook::plan_at(project_root, req.launcher) {
        Ok(plan) => plan,
        Err(reason) => {
            writeln!(err, "{}", hook_skipped_line(&reason))?;
            return Ok(None);
        }
    };
    plan.apply()?;
    Ok(Some(HookRow {
        already: plan.action == setup_hook::HookAction::Unchanged,
        gitignore_added: plan.adds_gitignore_line(),
    }))
}

/// Write the habit files for `harness`. Claude Code gets the marked block in
/// `AGENTS.md` or `CLAUDE.md` ([`plan_claude_habit`]); Cursor gets the
/// always-on rule. `--harness none` writes neither, and setup never creates
/// `AGENTS.md`.
///
/// Returns the card's habit rows, in order: `AGENTS.md`, `CLAUDE.md`, then the
/// Cursor rule.
fn install_habit(
    project_root: &Path,
    harness: Harness,
    scope: Scope,
    user_home: &Path,
) -> std::io::Result<Vec<Habit>> {
    let (claude, cursor) = habit_targets(harness);
    let mut habits = Vec::with_capacity(3);
    if claude && scope == Scope::User {
        let path = under_home(user_home, CLAUDE_USER_MD);
        if let Some(text) = user_claude_md(&path)? {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            dreamd_core::io::write_atomic(&path, text.as_bytes())?;
        }
        habits.push(Habit::UserClaudeBlock);
    } else if claude {
        let plan = plan_claude_habit_at(project_root)?;
        if let Some(text) = &plan.agents_md {
            std::fs::write(project_root.join(AGENTS_MD), text)?;
        }
        if let Some(text) = &plan.claude_md {
            std::fs::write(project_root.join(CLAUDE_MD), text)?;
        }
        habits.extend(plan.habits);
    }
    if cursor {
        let dir = project_root.join(".cursor").join("rules");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(project_root.join(CURSOR_RULE), CURSOR_RECALL_RULE)?;
        habits.push(Habit::CursorRule);
    }
    Ok(habits)
}

/// The new `~/.claude/CLAUDE.md` bytes with the dreamd block merged in, or
/// `None` when the file already holds exactly that (DMD-73). Every other byte
/// of the file is kept.
fn user_claude_md(path: &Path) -> std::io::Result<Option<String>> {
    let before = read_habit_file(path)?;
    let after = merge_claude_md(before.as_deref().unwrap_or(""));
    Ok((before.as_deref() != Some(after.as_str())).then_some(after))
}

fn write_first_lesson_prompt(err: &mut dyn Write) -> std::io::Result<()> {
    writeln!(err)?;
    writeln!(
        err,
        "  What should the next agent in this repo already know?"
    )?;
    writeln!(err, "  One sentence. Press Enter to skip.")?;
    write!(err, "  > ")?;
    err.flush()
}

/// One sentence, or `None` when they skip (blank line, EOF, or an unreadable
/// line). There is no re-ask: any other line is the sentence.
pub(crate) fn prompt_first_lesson(
    input: &mut dyn BufRead,
    err: &mut dyn Write,
) -> std::io::Result<Option<String>> {
    write_first_lesson_prompt(err)?;
    let answer = read_answer(input);
    if answer.is_empty() || answer == UNREADABLE_ANSWER {
        return Ok(None);
    }
    Ok(Some(answer))
}

/// Store `sentence` and return the id the coordinator minted.
///
/// A live daemon owns the log, so the append goes through it. Otherwise a
/// short-lived coordinator writes the line and shuts down before `watch`
/// opens the same file. The returned sentence is the redacted text that
/// landed, which is what the card tells them to ask.
fn record_first_lesson(
    project_root: &Path,
    daemon_home: &Path,
    sentence: &str,
    launcher: Launcher,
) -> Result<RecordedLesson, String> {
    let redaction = dreamd_core::config::load_config(project_root)
        .map(|config| config.redaction)
        .unwrap_or(true);
    let stored = dreamd_core::redaction::redact(sentence, redaction);
    if stored.trim().is_empty() {
        return Err("the sentence was empty after redaction".to_string());
    }
    let event_id = if open_daemon_store(daemon_home, project_root, launcher).is_some() {
        append_via_daemon(daemon_home, project_root, &stored, launcher)?
    } else {
        append_in_process(project_root, &stored)?
    };
    Ok(RecordedLesson {
        sentence: stored,
        event_id,
    })
}

fn learning_for(stored: &str) -> Result<dreamd_protocol::AgentLearning, String> {
    dreamd_core::ingress::LearnIngress::build_agent_learning(
        stored,
        "setup",
        FIRST_LESSON_SKILL,
        None,
        None,
        // `stored` is already redacted, and `redact` is idempotent, so a second pass would change nothing.
        false,
    )
    .map_err(|e| e.to_string())
}

fn append_in_process(project_root: &Path, stored: &str) -> Result<String, String> {
    use dreamd_core::writer_lock::{WriterKind, WriterLock};

    let learning = learning_for(stored)?;
    let root = AgentRoot::new(project_root);
    // Refuses while `dreamd watch` or an in-process `dreamd mcp` writes this
    // project; held until the coordinator has shut down.
    let lock = WriterLock::acquire(&root, WriterKind::Setup).map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async {
        let supervisor = dreamd_core::server::Supervisor::start(
            &root,
            &lock,
            dreamd_core::server::COORDINATOR_CHANNEL_CAPACITY,
            None,
        )
        .map_err(|e| e.to_string())?;
        let tx = supervisor.sender();
        let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
        tx.send(
            dreamd_core::coordinator::MemoryCoordinatorMsg::AppendLearning {
                evidence: dreamd_core::labels::AppendEvidence::in_process(),
                learning,
                client_dedup_key: None,
                response_tx: resp_tx,
            },
        )
        .await
        .map_err(|_| "coordinator unavailable".to_string())?;
        // `shutdown` sends on the supervisor's own sender. This clone has to
        // be gone first, or the actor can observe it after `Shutdown`.
        drop(tx);
        let outcome = resp_rx
            .await
            .map_err(|_| "coordinator dropped".to_string())?
            .map_err(|e| e.to_string())?;
        supervisor.shutdown().await;
        Ok(outcome.id.as_str().to_string())
    })
}

fn append_via_daemon(
    daemon_home: &Path,
    project_root: &Path,
    stored: &str,
    launcher: Launcher,
) -> Result<String, String> {
    let store = open_daemon_store(daemon_home, project_root, launcher)
        .ok_or_else(|| "daemon is not reachable".to_string())?;
    let req = dreamd_core::memory_store::AppendRequest {
        x_source: None,
        content: stored.to_string(),
        source_harness: "setup".to_string(),
        skill_action: FIRST_LESSON_SKILL.to_string(),
        pain: None,
        importance: None,
        client_dedup_key: None,
        pinned: false,
        trust_cap: None,
        content_origin: None,
        client_auth: None,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async {
        let response = dreamd_core::memory_store::MemoryStore::append(&store, req)
            .await
            .map_err(|e| e.to_string())?;
        Ok(response.id)
    })
}

/// A daemon that is actually accepting connections, or `None` so the caller
/// opens its own coordinator. It probes what `daemon_is_live` probes: the
/// socket on Unix, the loopback listener `server.json` names elsewhere, so a
/// running `watch` stays the only writer.
fn open_daemon_store(
    daemon_home: &Path,
    project_root: &Path,
    launcher: Launcher,
) -> Option<dreamd_core::memory_store::DaemonStore> {
    let header = std::fs::canonicalize(project_root)
        .unwrap_or_else(|_| project_root.to_path_buf())
        .to_string_lossy()
        .into_owned();
    #[cfg(unix)]
    {
        let _ = daemon_home;
        let path = resolve_socket()?;
        if !socket_is_live(&path) {
            return None;
        }
        Some(dreamd_core::memory_store::DaemonStore::uds(
            path, header, launcher,
        ))
    }
    #[cfg(not(unix))]
    {
        let home = DaemonHome::new(daemon_home);
        let server_json = home.server_json();
        if !dreamd_core::daemon_client::tcp_daemon_is_live(&server_json) {
            return None;
        }
        let endpoint = dreamd_core::daemon_client::read_server_json(&server_json).ok()?;
        let token = dreamd_core::daemon_client::read_auth_token(&home.auth_json()).ok()?;
        Some(dreamd_core::memory_store::DaemonStore::tcp(
            endpoint, token, header, launcher,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// The two habits every card before DRM-153 knew.
    const HABIT_CLAUDE: Habit = Habit::ClaudeBlock;
    const HABIT_CURSOR: Habit = Habit::CursorRule;

    /// The root a test card's `--harness none` MCP block names.
    const CARD_ROOT: &str = "/work/project";

    /// Drive a prompt with canned bytes on stdin, returning the answer + the
    /// prompt copy. The sink is the *err* sink: prompts are written to stderr
    /// (see [`write_harness_prompt`]), so a test capturing stdout would capture
    /// nothing.
    fn ask_bytes<T>(
        prompt: fn(&mut dyn BufRead, &mut dyn Write) -> std::io::Result<T>,
        typed: &[u8],
    ) -> (T, String) {
        let mut input = Cursor::new(typed.to_vec());
        let mut err = Vec::new();
        let answer = prompt(&mut input, &mut err).expect("prompt must not fail on an in-memory io");
        (
            answer,
            String::from_utf8(err).expect("prompt copy is utf-8"),
        )
    }

    /// [`ask_bytes`] for the ordinary case: what a person typed.
    fn ask<T>(
        prompt: fn(&mut dyn BufRead, &mut dyn Write) -> std::io::Result<T>,
        typed: &str,
    ) -> (T, String) {
        ask_bytes(prompt, typed.as_bytes())
    }

    /// Marker unique to one rendering of the harness prompt, so counting it
    /// counts re-asks.
    const HARNESS_MARKER: &str = "  [1-4, default 1]: ";
    const WATCH_MARKER: &str = "  [y/N]: ";

    /// BZR-1468 test 8: both habit files ask for the hit's `id`, which every
    /// recall hit now carries, and neither asks for an "event id".
    #[test]
    fn habit_text_asks_for_the_hit_id() {
        for (name, text) in [
            ("CLAUDE_BLOCK_BODY", CLAUDE_BLOCK_BODY),
            ("AGENTS_BLOCK_BODY", AGENTS_BLOCK_BODY),
            ("CURSOR_RECALL_RULE", CURSOR_RECALL_RULE),
        ] {
            assert!(
                text.contains("quote one line of its content and its id in the reply."),
                "{name} must ask for the hit's id: {text}"
            );
            assert!(
                !text.contains("event id"),
                "{name} must not ask for an event id: {text}"
            );
        }
    }

    #[test]
    fn setup_not_a_tty_matches_reset_vocabulary() {
        assert_eq!(
            SetupError::NotATty.to_string(),
            super::super::confirm::ConfirmError::NotATty.to_string()
        );
        // The two commands must refuse in the same words, so drift in either
        // one fails here rather than shipping.
        assert_eq!(
            SetupError::NotATty.to_string(),
            super::super::reset::ResetError::NotATty.to_string(),
            "setup and reset must share one non-tty refusal line"
        );
    }

    #[test]
    fn harness_prompt_bare_enter_is_claude() {
        let (harness, printed) = ask(prompt_harness, "\n");
        assert_eq!(
            harness,
            Harness::Claude,
            "the wizard default is claude, not the clap default both"
        );
        assert_eq!(
            printed.matches(HARNESS_MARKER).count(),
            1,
            "a valid answer must not re-ask; got: {printed:?}"
        );
    }

    #[test]
    fn harness_prompt_maps_each_choice() {
        for (typed, expected) in [
            ("1\n", Harness::Claude),
            ("2\n", Harness::Cursor),
            ("3\n", Harness::Both),
            ("4\n", Harness::None),
        ] {
            let (harness, _) = ask(prompt_harness, typed);
            assert_eq!(harness, expected, "choice {typed:?} must map to {expected}");
        }
    }

    #[test]
    fn harness_prompt_re_asks_once_then_accepts() {
        let (harness, printed) = ask(prompt_harness, "banana\n3\n");
        assert_eq!(harness, Harness::Both, "the second, valid answer wins");
        assert_eq!(
            printed.matches(HARNESS_MARKER).count(),
            2,
            "exactly one re-ask; got: {printed:?}"
        );
    }

    #[test]
    fn harness_prompt_two_bad_answers_fall_back_without_looping() {
        let (harness, printed) = ask(prompt_harness, "banana\nkiwi\n");
        assert_eq!(
            harness,
            Harness::Claude,
            "a second unparseable answer takes the default, never a third ask"
        );
        assert_eq!(
            printed.matches(HARNESS_MARKER).count(),
            2,
            "must not loop past one re-ask; got: {printed:?}"
        );
    }

    #[test]
    fn harness_prompt_eof_is_the_default() {
        // Closed stdin: `read_line` returns Ok(0) forever. Treating that as a
        // blank answer is what keeps this from spinning.
        let (harness, printed) = ask(prompt_harness, "");
        assert_eq!(harness, Harness::Claude);
        assert_eq!(
            printed.matches(HARNESS_MARKER).count(),
            1,
            "EOF is a blank answer, not an error to re-ask; got: {printed:?}"
        );
    }

    #[test]
    fn harness_prompt_survives_invalid_utf8() {
        // `BufRead::read_line` returns `ErrorKind::InvalidData` on non-UTF-8
        // bytes. Propagating that would surface as `SetupError::Io` and end the
        // install with exit 1 and no `.agent/` — a stray `0xFF` at the prompt
        // must cost a re-ask, not the run.
        let mut input = Cursor::new(vec![0xFF, b'\n', b'3', b'\n']);
        let mut err = Vec::new();
        let answer = prompt_harness(&mut input, &mut err);
        assert!(
            answer.is_ok(),
            "an unreadable line must never fail the prompt; got: {answer:?}"
        );
        assert_eq!(
            answer.unwrap(),
            Harness::Both,
            "the bad bytes are consumed through the newline, so the re-ask reads \
             the following good line"
        );
        let printed = String::from_utf8(err).expect("prompt copy is utf-8");
        assert_eq!(
            printed.matches(HARNESS_MARKER).count(),
            2,
            "exactly one re-ask, same as any other unparseable answer; got: {printed:?}"
        );
    }

    #[test]
    fn harness_prompt_invalid_utf8_alone_takes_the_default() {
        // Nothing readable follows, so the re-ask hits EOF and the run lands on
        // the wizard default rather than erroring out.
        let (harness, _) = ask_bytes(prompt_harness, &[0xFF, b'\n']);
        assert_eq!(harness, HARNESS_PROMPT_DEFAULT);
    }

    /// DMD-73: at the default scope the prompt names the user-level files.
    #[test]
    fn harness_prompt_names_the_user_files_at_user_scope() {
        let (_, printed) = ask(
            |input, err| prompt_harness_at(Scope::User, input, err),
            "1\n",
        );
        assert!(
            printed.contains("1) Claude Code        \u{2192} ~/.claude.json\n"),
            "{printed}"
        );
        assert!(
            printed.contains("2) Cursor             \u{2192} ~/.cursor/mcp.json\n"),
            "{printed}"
        );
    }

    #[test]
    fn harness_prompt_copy_is_the_ratified_block() {
        let (_, printed) = ask(prompt_harness, "1\n");
        assert_eq!(
            printed,
            "\n  Which coding agent are you wiring up?\n    1) Claude Code        \u{2192} .mcp.json\n    2) Cursor             \u{2192} .cursor/mcp.json\n    3) Both\n    4) Skip \u{2014} I'll wire it myself\n  [1-4, default 1]: ",
            "the harness prompt copy is fixed"
        );
    }

    #[test]
    fn watch_prompt_answers() {
        for (typed, expected) in [
            ("\n", false),
            ("y\n", true),
            ("YES\n", true),
            ("n\n", false),
            ("banana\nY\n", true),
            ("banana\nbanana\n", false),
            ("", false),
        ] {
            let (answer, _) = ask(prompt_start_watch, typed);
            assert_eq!(answer, expected, "{typed:?} must answer {expected}");
        }
    }

    #[test]
    fn watch_prompt_re_asks_at_most_once() {
        let (_, printed) = ask(prompt_start_watch, "banana\nbanana\n");
        assert_eq!(
            printed.matches(WATCH_MARKER).count(),
            2,
            "exactly one re-ask, then the default; got: {printed:?}"
        );
    }

    #[test]
    fn watch_prompt_copy_is_the_ratified_block() {
        let (_, printed) = ask(prompt_start_watch, "y\n");
        assert_eq!(
            printed,
            "\n  Start the shared memory daemon now? It serializes writes across agents.\n  [y/N]: ",
            "the watch prompt copy is fixed"
        );
    }

    /// Render a card into a String. Pure — no filesystem, no daemon.
    fn render(card: &Card<'_>) -> String {
        let mut out = Vec::new();
        write_success_card(card, &mut out).expect("card writing must not fail on an in-memory io");
        String::from_utf8(out).expect("card copy is utf-8")
    }

    /// A card with every input named, and no lesson.
    fn card_with(
        init: InitOutcome,
        launcher: Launcher,
        harness: Harness,
        wired: &[&'static str],
        habits: &[Habit],
        daemon_live: bool,
        ask_star: bool,
    ) -> String {
        render(&Card {
            init,
            wired,
            habits,
            hook: None,
            harness,
            scope: Scope::Project,
            project_root: Path::new(CARD_ROOT),
            daemon_live,
            started_daemon: false,
            lesson: None,
            launcher,
            ask_star,
            commit: None,
        })
    }

    /// The habits `install_habit` returns for `harness` with no `AGENTS.md`.
    fn habits_for(harness: Harness) -> &'static [Habit] {
        match harness {
            Harness::Claude => &[HABIT_CLAUDE],
            Harness::Cursor => &[HABIT_CURSOR],
            Harness::Both => &[HABIT_CLAUDE, HABIT_CURSOR],
            Harness::None => &[],
        }
    }

    /// A first run's card: a new store, a `dreamd` binary, and the habit
    /// files `harness` owns.
    fn card(wired: &[&'static str], harness: Harness, daemon_live: bool) -> String {
        card_with(
            InitOutcome::Scaffolded,
            Launcher::Binary,
            harness,
            wired,
            habits_for(harness),
            daemon_live,
            false,
        )
    }

    /// The card is fixed copy, so it is asserted whole — the same
    /// way the two prompts are. Substring checks let blank-line layout and the
    /// `Next:`/`Undo:` indentation drift without a single test going red; this
    /// is the assertion that makes any card edit deliberate.
    ///
    /// BZR-1469 test 1: a first run under a `dreamd` binary lists everything
    /// it wrote, and Undo names each of them, `.agent/` last.
    #[test]
    fn wired_card_copy_is_frozen() {
        assert_eq!(
            card_with(
                InitOutcome::Scaffolded,
                Launcher::Binary,
                Harness::Claude,
                &[".mcp.json"],
                &[HABIT_CLAUDE],
                false,
                false,
            ),
            concat!(
                "\n",
                "\u{2713} dreamd is set up.\n",
                "\n",
                "  scaffolded   .agent/\n",
                "  registered   ~/.agent/registry.toml\n",
                "  gitignore    .gitignore  (+ /.agent/.dreamd/ /.agent/captures/)\n",
                "  wired        .mcp.json  (dreamd \u{2192} npx -y dreamd-mcp)\n",
                "  habit        CLAUDE.md  (dreamd block)\n",
                "  daemon       not running \u{2014} start it with: dreamd watch\n",
                "\n",
                "  Next: reload Claude Code, then ask your agent:\n",
                "        \"What has dreamd remembered about this codebase?\"\n",
                "        You should see it call search_nodes.\n",
                "\n",
                "  Undo:\n",
                "        Remove the \"dreamd\" block from .mcp.json.\n",
                "        Remove the dreamd block (<!-- dreamd:start --> to <!-- dreamd:end -->) from CLAUDE.md.\n",
                "        Remove the /.agent/.dreamd/ and /.agent/captures/ lines from .gitignore.\n",
                "        Run `dreamd init --uninstall-project` to remove the registry entry.\n",
                "        Delete .agent/ last: it holds this project's memory.\n",
                "        Re-run with --no-write-mcp to skip the MCP config writes.\n",
                "\n",
                "  Source, docs, issues: https://github.com/botzrDev/dreamd\n",
            ),
            "the success card copy is fixed"
        );
    }

    /// The `--no-write-mcp` shape: a harness was chosen but no MCP config was
    /// written, so the `wired` rows give way to the copy-paste MCP block naming
    /// the file that harness reads. Undo is still printed, without the MCP
    /// lines, because the habit, the `.gitignore` line, the registry entry and
    /// the store were all written (BZR-1469 test 2).
    #[test]
    fn skipped_card_copy_is_frozen() {
        assert_eq!(
            card_with(
                InitOutcome::Scaffolded,
                Launcher::Binary,
                Harness::Claude,
                &[],
                &[HABIT_CLAUDE],
                false,
                false,
            ),
            concat!(
                "\n",
                "\u{2713} dreamd is set up.\n",
                "\n",
                "  scaffolded   .agent/\n",
                "  registered   ~/.agent/registry.toml\n",
                "  gitignore    .gitignore  (+ /.agent/.dreamd/ /.agent/captures/)\n",
                "  habit        CLAUDE.md  (dreamd block)\n",
                "  daemon       not running \u{2014} start it with: dreamd watch\n",
                "\n",
                "  Next: add the dreamd MCP server to .mcp.json:\n",
                "          {\"mcpServers\":{\"dreamd\":{\"command\":\"npx\",\"args\":[\"-y\",\"dreamd-mcp\"]}}}\n",
                "        then reload your harness and ask your agent:\n",
                "        \"What has dreamd remembered about this codebase?\"\n",
                "        You should see it call search_nodes.\n",
                "\n",
                "  Undo:\n",
                "        Remove the dreamd block (<!-- dreamd:start --> to <!-- dreamd:end -->) from CLAUDE.md.\n",
                "        Remove the /.agent/.dreamd/ and /.agent/captures/ lines from .gitignore.\n",
                "        Run `dreamd init --uninstall-project` to remove the registry entry.\n",
                "        Delete .agent/ last: it holds this project's memory.\n",
                "\n",
                "  Source, docs, issues: https://github.com/botzrDev/dreamd\n",
            ),
            "the success card copy is fixed"
        );
    }

    /// BZR-1469 test 3: under the npx shim every command the card names is
    /// the npx form (spec §3.5, byte for byte).
    #[test]
    fn npx_card_copy_is_frozen() {
        assert_eq!(
            card_with(
                InitOutcome::Scaffolded,
                Launcher::Npx,
                Harness::Both,
                &[".mcp.json", ".cursor/mcp.json"],
                &[HABIT_CLAUDE, HABIT_CURSOR],
                false,
                false,
            ),
            concat!(
                "\n",
                "\u{2713} dreamd is set up.\n",
                "\n",
                "  scaffolded   .agent/\n",
                "  registered   ~/.agent/registry.toml\n",
                "  gitignore    .gitignore  (+ /.agent/.dreamd/ /.agent/captures/)\n",
                "  wired        .mcp.json  (dreamd \u{2192} npx -y dreamd-mcp)\n",
                "  wired        .cursor/mcp.json  (dreamd \u{2192} npx -y dreamd-mcp)\n",
                "  habit        CLAUDE.md  (dreamd block)\n",
                "  habit        .cursor/rules/dreamd-recall.mdc\n",
                "  daemon       not running \u{2014} start it with: npx -y dreamd-mcp watch\n",
                "\n",
                "  Next: reload Claude Code and Cursor, then ask your agent:\n",
                "        \"What has dreamd remembered about this codebase?\"\n",
                "        You should see it call search_nodes.\n",
                "\n",
                "  Undo:\n",
                "        Remove the \"dreamd\" block from .mcp.json and .cursor/mcp.json.\n",
                "        Remove the dreamd block (<!-- dreamd:start --> to <!-- dreamd:end -->) from CLAUDE.md.\n",
                "        Delete .cursor/rules/dreamd-recall.mdc.\n",
                "        Remove the /.agent/.dreamd/ and /.agent/captures/ lines from .gitignore.\n",
                "        Run `npx -y dreamd-mcp init --uninstall-project` to remove the registry entry.\n",
                "        Delete .agent/ last: it holds this project's memory.\n",
                "        Re-run with --no-write-mcp to skip the MCP config writes.\n",
                "\n",
                "  Source, docs, issues: https://github.com/botzrDev/dreamd\n",
            ),
            "the npx success card copy is fixed"
        );
    }

    /// The star line is one extra line under the source line, and only when
    /// the caller asks. The rest of the card is the frozen first-run copy.
    #[test]
    fn star_line_is_one_extra_line_when_asked() {
        let without = card_with(
            InitOutcome::Scaffolded,
            Launcher::Binary,
            Harness::Claude,
            &[".mcp.json"],
            &[HABIT_CLAUDE],
            false,
            false,
        );
        let with = card_with(
            InitOutcome::Scaffolded,
            Launcher::Binary,
            Harness::Claude,
            &[".mcp.json"],
            &[HABIT_CLAUDE],
            false,
            true,
        );
        assert_eq!(
            with,
            format!("{without}  A star there helps others find it.\n"),
            "the star line is the only addition"
        );
        assert!(
            without.ends_with("  Source, docs, issues: https://github.com/botzrDev/dreamd\n"),
            "{without}"
        );
        assert!(!without.contains("A star there"), "{without}");
    }

    /// BZR-1469 test 4: a rerun marks the store and the entry as already
    /// there, and its Undo never suggests deleting `.agent/` (D2).
    #[test]
    fn rerun_card_leaves_the_store_out_of_undo() {
        let rendered = card_with(
            InitOutcome::AlreadyInitialized,
            Launcher::Binary,
            Harness::Claude,
            &[".mcp.json"],
            &[HABIT_CLAUDE],
            false,
            false,
        );
        assert!(
            rendered.contains("  store        .agent/  (already there)\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("  registered   ~/.agent/registry.toml  (already there)\n"),
            "{rendered}"
        );
        assert!(
            !rendered
                .lines()
                .any(|l| l.starts_with("  scaffolded") || l.starts_with("  gitignore")),
            "a rerun created no store and added no .gitignore line; got: {rendered}"
        );
        assert!(
            !rendered.contains("Delete .agent/"),
            "a rerun must never suggest deleting the memory; got: {rendered}"
        );
        assert!(
            !rendered.contains("from .gitignore"),
            "a rerun added no .gitignore line to undo; got: {rendered}"
        );
        assert!(
            rendered
                .contains("Run `dreamd init --uninstall-project` to remove the registry entry."),
            "{rendered}"
        );
    }

    /// BZR-1469 test 5: a store that was there but unregistered gets a new
    /// entry, so only the store is marked, and Undo is printed with nothing
    /// wired.
    #[test]
    fn registered_card_marks_only_the_store() {
        let rendered = card_with(
            InitOutcome::Registered,
            Launcher::Binary,
            Harness::Claude,
            &[],
            &[],
            false,
            false,
        );
        assert!(
            rendered.contains("  store        .agent/  (already there)\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("  registered   ~/.agent/registry.toml\n"),
            "this run added the entry, so it is not marked; got: {rendered}"
        );
        assert!(
            rendered
                .contains("Run `dreamd init --uninstall-project` to remove the registry entry."),
            "Undo is printed even with nothing wired; got: {rendered}"
        );
        assert!(!rendered.contains("Delete .agent/"), "{rendered}");
        assert!(!rendered.contains("  gitignore"), "{rendered}");
    }

    fn next_steps(launcher: Launcher) -> String {
        let dir = Path::new("/nonexistent/bzr1469");
        let req = SetupRequest {
            cwd: dir,
            daemon_home: dir,
            harness: Harness::Claude,
            scope: Scope::User,
            user_home: dir,
            write_mcp: true,
            force: false,
            start_watch: false,
            dry_run: true,
            yes: true,
            interactive: Interactive::default(),
            launcher,
            capture_hook: true,
        };
        let mut out = Vec::new();
        write_next_steps(&req, dir, &mut out).expect("next steps on an in-memory io");
        String::from_utf8(out).expect("next steps are utf-8")
    }

    /// BZR-1469 test 6: the dry-run next steps name the launcher's command.
    #[test]
    fn next_steps_name_the_launcher_command() {
        let npx = next_steps(Launcher::Npx);
        assert!(npx.contains(": npx -y dreamd-mcp watch"), "{npx}");
        assert!(!npx.contains(": dreamd watch"), "{npx}");
        let binary = next_steps(Launcher::Binary);
        assert!(binary.contains(": dreamd watch\n"), "{binary}");
    }

    /// BZR-1469 test 8: the spawn-failure hint names the launcher's command.
    #[test]
    fn watch_spawn_failure_line_names_the_launcher() {
        let e = std::io::Error::other("boom");
        let npx = watch_spawn_failed_line(Launcher::Npx, &e);
        assert!(
            npx.ends_with("run `npx -y dreamd-mcp watch` yourself."),
            "{npx}"
        );
        let binary = watch_spawn_failed_line(Launcher::Binary, &e);
        assert!(binary.ends_with("run `dreamd watch` yourself."), "{binary}");
    }

    #[test]
    fn card_lists_every_wired_target_and_undoes_both() {
        let rendered = card(&[".mcp.json", ".cursor/mcp.json"], Harness::Both, false);
        assert_eq!(
            rendered
                .lines()
                .filter(|l| l.starts_with("  wired"))
                .count(),
            2,
            "one row per wired target; got: {rendered}"
        );
        assert!(
            rendered.contains(
                "  Undo:\n        Remove the \"dreamd\" block from .mcp.json and .cursor/mcp.json.\n"
            ),
            "Undo must name every file setup touched; got: {rendered}"
        );
    }

    #[test]
    fn card_reports_a_live_daemon_without_a_start_hint() {
        let rendered = card(&[".mcp.json"], Harness::Claude, true);
        assert!(
            rendered.contains("  daemon       running"),
            "got: {rendered}"
        );
        assert!(
            !rendered.contains("start it with"),
            "a running daemon needs no start hint; got: {rendered}"
        );
    }

    #[test]
    fn card_spells_out_the_harness_by_name() {
        for (harness, expected) in [
            (Harness::Claude, "Claude Code"),
            (Harness::Cursor, "Cursor"),
            (Harness::Both, "Claude Code and Cursor"),
        ] {
            let rendered = card(harness.config_targets(), harness, false);
            assert!(
                rendered.contains(&format!("  Next: reload {expected}, then ask your agent:")),
                "{harness} must read as {expected:?}; got: {rendered}"
            );
        }
    }

    /// Column where a card row's value starts: past the two-space gutter, the
    /// label word, and the padding that follows it. Computed, never eyeballed.
    fn value_column(line: &str) -> usize {
        let after_gutter = &line[CARD_GUTTER.len()..];
        let label_len = after_gutter
            .find(' ')
            .expect("a card row is `label` then padding then value");
        let padding =
            after_gutter[label_len..].len() - after_gutter[label_len..].trim_start().len();
        CARD_GUTTER.len() + label_len + padding
    }

    /// Every label lands its value on one column. `store` never shares a
    /// card with `scaffolded`, so it is checked on a second, rerun card.
    #[test]
    fn card_rows_share_one_value_column() {
        let first_run = card(&[".mcp.json"], Harness::Claude, false);
        let rerun = card_with(
            InitOutcome::AlreadyInitialized,
            Launcher::Binary,
            Harness::Claude,
            &[".mcp.json"],
            &[HABIT_CLAUDE],
            false,
            false,
        );
        let rows = [
            (&first_run, "  scaffolded"),
            (&first_run, "  registered"),
            (&first_run, "  gitignore"),
            (&first_run, "  wired"),
            (&first_run, "  habit"),
            (&first_run, "  daemon"),
            (&rerun, "  store"),
        ];
        let columns: Vec<usize> = rows
            .iter()
            .map(|(rendered, prefix)| {
                let line = rendered
                    .lines()
                    .find(|l| l.starts_with(prefix))
                    .unwrap_or_else(|| panic!("card must have a {prefix:?} row; got: {rendered}"));
                value_column(line)
            })
            .collect();
        assert_eq!(
            columns,
            vec![CARD_VALUE_COLUMN; rows.len()],
            "every row's value must align; got: {first_run}{rerun}"
        );
    }

    #[test]
    fn card_copy_never_claims_dreamd_learns() {
        // The launch-copy rule, pinned at the unit level too so a card edit
        // fails here before it reaches the integration suite.
        for wired in [&[][..], &[".mcp.json"][..]] {
            let lowered = card(wired, Harness::Claude, false).to_lowercase();
            for banned in ["learns", "learned", "reflects", "thinks"] {
                assert!(
                    !lowered.contains(banned),
                    "card must never say {banned:?}; got: {lowered}"
                );
            }
        }
    }

    #[test]
    fn first_lesson_prompt_keeps_the_sentence_and_skip_is_blank() {
        let (sentence, printed) = ask(prompt_first_lesson, "axum handlers need IntoResponse\n");
        assert_eq!(sentence.as_deref(), Some("axum handlers need IntoResponse"));
        assert!(
            printed.contains("What should the next agent in this repo already know?"),
            "got: {printed:?}"
        );
        let (skipped, _) = ask(prompt_first_lesson, "\n");
        assert_eq!(skipped, None, "Enter skips the sentence");
        let (eof, _) = ask(prompt_first_lesson, "");
        assert_eq!(eof, None, "EOF skips the sentence");
    }

    /// DRM-100 test 23: while git has no commit of the log, the card names the
    /// commit between the daemon row and `Next:`.
    #[test]
    fn card_names_the_commit_while_git_has_no_commit_of_the_log() {
        let command =
            "git add .agent .gitignore && git commit -m \"Add dreamd memory\" -- .agent .gitignore";
        let rendered = render(&Card {
            init: InitOutcome::Scaffolded,
            wired: &[".mcp.json"],
            habits: &[HABIT_CLAUDE],
            hook: None,
            harness: Harness::Claude,
            scope: Scope::Project,
            project_root: Path::new(CARD_ROOT),
            daemon_live: false,
            started_daemon: false,
            lesson: None,
            launcher: Launcher::Binary,
            ask_star: false,
            commit: Some(command),
        });
        let command_line = format!("          {command}");
        let block = [
            "  daemon       not running \u{2014} start it with: dreamd watch",
            "",
            "  Commit: git has no commit of .agent/ yet, and `git clean -fd` deletes it.",
            "          From the project root, run:",
            command_line.as_str(),
            "",
            "  Next: reload Claude Code, then ask your agent:",
            "",
        ]
        .join("\n");
        assert!(rendered.contains(&block), "{rendered}");
    }

    /// DMD-89 (T131-04): when this run started the daemon, Undo names the
    /// command that stops it, in the launcher's form, before the line that
    /// deletes the store it serves. A run that started nothing keeps the
    /// registry-only line.
    #[test]
    fn undo_stops_the_daemon_this_run_started_before_deleting_the_store() {
        let card_for = |launcher, started_daemon| {
            render(&Card {
                init: InitOutcome::Scaffolded,
                wired: &[".mcp.json"],
                habits: &[HABIT_CLAUDE],
                hook: None,
                harness: Harness::Claude,
                scope: Scope::Project,
                project_root: Path::new(CARD_ROOT),
                daemon_live: true,
                started_daemon,
                lesson: None,
                launcher,
                ask_star: false,
                commit: None,
            })
        };
        let undo_lines = |rendered: &str| -> Vec<String> {
            rendered
                .lines()
                .skip_while(|l| *l != "  Undo:")
                .skip(1)
                .take_while(|l| !l.is_empty())
                .map(|l| l.trim().to_string())
                .collect()
        };

        // Off Unix, `uninstall` stops no process, so the line names stopping
        // the daemon by hand; the order rule is the same.
        let stop_marker = |command: &'static str| if cfg!(unix) { command } else { "Task Manager" };
        for (launcher, command) in [
            (Launcher::Binary, "dreamd uninstall --keep-caches"),
            (Launcher::Npx, "npx -y dreamd-mcp uninstall --keep-caches"),
        ] {
            let lines = undo_lines(&card_for(launcher, true));
            let marker = stop_marker(command);
            let stop = lines
                .iter()
                .position(|l| l.contains(marker))
                .unwrap_or_else(|| panic!("Undo must name `{marker}`; got: {lines:?}"));
            let delete = lines
                .iter()
                .position(|l| l.starts_with("Delete .agent/"))
                .expect("a first run names deleting .agent/");
            assert!(
                stop < delete,
                "stop the daemon before deleting the store: {lines:?}"
            );
            if cfg!(unix) {
                assert_eq!(
                    lines[stop],
                    format!("Run `{command}` to stop the daemon setup started and remove the registry entry.")
                );
                assert!(
                    !lines.iter().any(|l| l.contains("init --uninstall-project")),
                    "the stop line already removes the registry entry: {lines:?}"
                );
            }
        }

        let lines = undo_lines(&card_for(Launcher::Binary, false));
        assert!(
            lines.contains(
                &"Run `dreamd init --uninstall-project` to remove the registry entry.".to_string()
            ),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("uninstall --keep-caches")),
            "a daemon this run did not start is left alone: {lines:?}"
        );
    }

    #[test]
    fn card_with_a_lesson_names_the_sentence_and_the_id() {
        let lesson = RecordedLesson {
            sentence: "axum handlers need IntoResponse".to_string(),
            event_id: "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string(),
        };
        let rendered = render(&Card {
            init: InitOutcome::Scaffolded,
            wired: &[".mcp.json"],
            habits: &[HABIT_CLAUDE],
            hook: None,
            harness: Harness::Claude,
            scope: Scope::Project,
            project_root: Path::new(CARD_ROOT),
            daemon_live: false,
            started_daemon: false,
            lesson: Some(&lesson),
            launcher: Launcher::Binary,
            ask_star: false,
            commit: None,
        });
        assert!(
            rendered.contains("axum handlers need IntoResponse"),
            "{rendered}"
        );
        assert!(
            rendered.contains("It should quote that sentence and evt_01ARZ3NDEKTSV4RRFFQ69G5FAV."),
            "{rendered}"
        );
        assert!(rendered.contains("search_nodes"), "{rendered}");
        assert!(
            !rendered.contains("What has dreamd remembered"),
            "a stored sentence replaces the generic verify line; got: {rendered}"
        );
    }

    #[test]
    fn cursor_rule_matches_adapter() {
        let adapter = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../adapters/cursor/.cursor/rules/dreamd-recall.mdc");
        let on_disk = std::fs::read_to_string(&adapter)
            .unwrap_or_else(|e| panic!("read {}: {e}", adapter.display()));
        assert_eq!(on_disk, CURSOR_RECALL_RULE);
    }

    #[test]
    fn merge_claude_md_replaces_a_marked_block_and_keeps_the_rest() {
        let existing = "intro\n\n<!-- dreamd:start -->\nold\n<!-- dreamd:end -->\n\noutro\n";
        let merged = merge_claude_md(existing);
        assert!(merged.starts_with("intro\n\n<!-- dreamd:start -->\n"));
        assert!(merged.contains("source_harness` set to \"claude-code\""));
        assert!(!merged.contains("old"));
        assert!(merged.ends_with("outro\n"), "got: {merged:?}");
        let fresh = merge_claude_md("");
        assert!(fresh.starts_with("<!-- dreamd:start -->\n"));
        assert!(fresh.ends_with("<!-- dreamd:end -->\n"));
    }

    /// DRM-153 test 1: the `AGENTS.md` body is the `CLAUDE.md` body with only
    /// the `source_harness` phrase changed.
    #[test]
    fn agents_block_differs_from_claude_block_only_in_source_harness() {
        let claude = "`source_harness` set to \"claude-code\",";
        let agents = "`source_harness` set to the name of the tool you run in, such as \
                      \"claude-code\", \"codex\" or \"cursor\",";
        assert_eq!(
            CLAUDE_BLOCK_BODY.matches(claude).count(),
            1,
            "{CLAUDE_BLOCK_BODY}"
        );
        assert_eq!(
            AGENTS_BLOCK_BODY.matches(agents).count(),
            1,
            "{AGENTS_BLOCK_BODY}"
        );
        assert_eq!(CLAUDE_BLOCK_BODY.replace(claude, agents), AGENTS_BLOCK_BODY);
        assert_eq!(
            agents_block(),
            format!("<!-- dreamd:start -->\n{AGENTS_BLOCK_BODY}<!-- dreamd:end -->\n")
        );
    }

    /// DRM-153 test 2: an import is a whole line, trimmed.
    #[test]
    fn imports_agents_md_takes_a_whole_line_only() {
        for text in [
            "@AGENTS.md\n",
            "@./AGENTS.md",
            "# Notes\n\n  @AGENTS.md  \nmore\n",
            "\t@./AGENTS.md\r\n",
        ] {
            assert!(imports_agents_md(text), "{text:?}");
        }
        for text in [
            "see @AGENTS.md here\n",
            "`@AGENTS.md`\n",
            "",
            "AGENTS.md\n",
            "@AGENTS.md.bak\n",
            "@../AGENTS.md\n",
            "@agents.md\n",
        ] {
            assert!(!imports_agents_md(text), "{text:?}");
        }
    }

    /// DRM-153 test 3: removing the block takes the blank line merge put
    /// before it, keeps every other byte, and is the identity with no block.
    #[test]
    fn remove_dreamd_block_takes_the_block_and_its_blank_line() {
        let block = claude_block();
        for user in ["# Mine\n", "@AGENTS.md\n\n# Claude only\n"] {
            assert_eq!(
                remove_dreamd_block(&merge_claude_md(user)),
                user,
                "{user:?}"
            );
        }
        assert_eq!(remove_dreamd_block(&merge_claude_md("# Mine")), "# Mine\n");
        assert_eq!(
            remove_dreamd_block(&format!("intro\n\n{block}\noutro\n")),
            "intro\n\noutro\n"
        );
        assert_eq!(
            remove_dreamd_block(&format!("intro\n{block}outro")),
            "intro\noutro"
        );
        assert_eq!(remove_dreamd_block(&block), "");
        for text in [
            "",
            "@AGENTS.md\n",
            "a\n\nb\n",
            "<!-- dreamd:end -->\n<!-- dreamd:start -->\n",
            "<!-- dreamd:start -->\nno end\n",
        ] {
            assert_eq!(remove_dreamd_block(text), text, "{text:?}");
        }
    }

    /// DRM-153 test 4: the card's habit rows, the D5 note, and the Undo lines,
    /// as exact text, for each case of §3.1.
    #[test]
    fn habit_rows_note_and_undo_per_case() {
        let undo_agents = "        Remove the dreamd block (<!-- dreamd:start --> to <!-- dreamd:end -->) from AGENTS.md.";
        let undo_claude = "        Remove the dreamd block (<!-- dreamd:start --> to <!-- dreamd:end -->) from CLAUDE.md.";
        let delete_claude = "        Delete CLAUDE.md.";
        let agents_row = "  habit        AGENTS.md  (dreamd block)";
        let claude_row = "  habit        CLAUDE.md  (dreamd block)";
        let note = "  Note: CLAUDE.md does not import AGENTS.md, so Claude Code does not load AGENTS.md here. Add a line `@AGENTS.md` to CLAUDE.md to load it.";
        // A case: its name, the habits, the card rows, the Undo lines, and
        // whether the card prints the note.
        type Case<'a> = (&'a str, &'a [Habit], &'a [&'a str], &'a [&'a str], bool);
        let cases: [Case<'_>; 5] = [
            (
                "no AGENTS.md",
                &[Habit::ClaudeBlock],
                &[claude_row],
                &[undo_claude],
                false,
            ),
            (
                "AGENTS.md, no CLAUDE.md",
                &[Habit::AgentsBlock, Habit::ClaudeImport],
                &[agents_row, "  habit        CLAUDE.md  (imports AGENTS.md)"],
                &[undo_agents, delete_claude],
                false,
            ),
            (
                "CLAUDE.md imports it and had a block",
                &[Habit::AgentsBlock, Habit::ClaudeBlockRemoved],
                &[
                    agents_row,
                    "  habit        CLAUDE.md  (dreamd block removed)",
                ],
                &[undo_agents],
                false,
            ),
            (
                "CLAUDE.md imports it, left unchanged",
                &[Habit::AgentsBlock],
                &[agents_row],
                &[undo_agents],
                false,
            ),
            (
                "CLAUDE.md does not import it",
                &[Habit::ClaudeBlockWithoutImport],
                &[claude_row],
                &[undo_claude],
                true,
            ),
        ];
        for (case, habits, rows, habit_undo, has_note) in cases {
            let rendered = card_with(
                InitOutcome::Scaffolded,
                Launcher::Binary,
                Harness::Claude,
                &[".mcp.json"],
                habits,
                false,
                false,
            );
            let got_rows: Vec<&str> = rendered
                .lines()
                .filter(|l| l.starts_with("  habit"))
                .collect();
            assert_eq!(got_rows, rows, "{case}: {rendered}");
            let undo: Vec<&str> = rendered
                .lines()
                .skip_while(|l| *l != "  Undo:")
                .skip(1)
                .take_while(|l| !l.is_empty())
                .collect();
            let mut want = vec!["        Remove the \"dreamd\" block from .mcp.json."];
            want.extend_from_slice(habit_undo);
            want.extend([
                "        Remove the /.agent/.dreamd/ and /.agent/captures/ lines from .gitignore.",
                "        Run `dreamd init --uninstall-project` to remove the registry entry.",
                "        Delete .agent/ last: it holds this project's memory.",
                "        Re-run with --no-write-mcp to skip the MCP config writes.",
            ]);
            assert_eq!(undo, want, "{case}: {rendered}");
            let noted = format!(
                "  daemon       not running \u{2014} start it with: dreamd watch\n\n{note}\n\n  Next:"
            );
            assert_eq!(rendered.contains(&noted), has_note, "{case}: {rendered}");
            assert_eq!(rendered.contains("Note:"), has_note, "{case}: {rendered}");
        }
    }

    /// `setup` scaffolds through `init::run`, so an existing store with no
    /// registry entry is registered and not rewritten.
    #[cfg(unix)]
    #[test]
    fn setup_registers_an_existing_store_that_has_no_registry_entry() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("Cargo.toml"), b"[package]\n").unwrap();
        let jsonl = project.path().join(".agent/episodic/AGENT_LEARNINGS.jsonl");
        std::fs::create_dir_all(jsonl.parent().unwrap()).unwrap();
        std::fs::write(&jsonl, b"keep\n").unwrap();
        let home = tempfile::tempdir().unwrap();
        let req = SetupRequest {
            cwd: project.path(),
            daemon_home: home.path(),
            harness: Harness::None,
            scope: Scope::Project,
            user_home: home.path(),
            write_mcp: false,
            force: false,
            start_watch: false,
            dry_run: false,
            yes: true,
            interactive: Interactive::default(),
            launcher: Launcher::Binary,
            capture_hook: true,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        run(&req, &mut out, &mut err).expect("setup");
        let stdout = String::from_utf8(out).unwrap();
        assert!(
            stdout.contains("dreamd: registered existing .agent/ in ~/.agent/registry.toml"),
            "{stdout}"
        );
        assert_eq!(std::fs::read(&jsonl).unwrap(), b"keep\n");
        let registry = std::fs::read_to_string(home.path().join("registry.toml")).unwrap();
        let canonical = std::fs::canonicalize(project.path()).unwrap();
        assert!(
            registry.contains(&canonical.to_string_lossy().to_string()),
            "{registry}"
        );
    }

    #[test]
    fn install_habit_writes_the_files_the_harness_owns() {
        // A temp dir under a root with no `AGENTS.md`, so this is §3.1's first
        // row.
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            install_habit(dir.path(), Harness::Both, Scope::Project, dir.path()).unwrap(),
            vec![HABIT_CLAUDE, HABIT_CURSOR],
            "the labels it wrote, in order"
        );
        let rule =
            std::fs::read_to_string(dir.path().join(".cursor/rules/dreamd-recall.mdc")).unwrap();
        assert!(rule.contains("alwaysApply: true"), "{rule}");
        assert!(rule.contains("search_nodes"), "{rule}");
        let claude = std::fs::read_to_string(dir.path().join("CLAUDE.md")).unwrap();
        assert!(claude.contains("<!-- dreamd:start -->"), "{claude}");
        assert!(claude.contains("claude-code"), "{claude}");

        let only = tempfile::tempdir().unwrap();
        assert!(
            install_habit(only.path(), Harness::None, Scope::Project, only.path())
                .unwrap()
                .is_empty()
        );
        assert!(!only.path().join("CLAUDE.md").exists());
        assert!(!only.path().join(".cursor/rules/dreamd-recall.mdc").exists());
    }

    #[test]
    fn first_lesson_appends_through_the_coordinator() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        // `dreamd setup` scaffolds with `init` before the first lesson; the
        // project writer lock never creates a missing `.agent/`.
        std::fs::create_dir(dir.path().join(".agent")).unwrap();
        let id = append_in_process(dir.path(), "axum handlers need IntoResponse")
            .expect("coordinator append");
        assert!(id.starts_with("evt_"), "{id}");
        assert_ne!(id, "evt_00000000000000000000000000");
        let log = std::fs::read_to_string(dir.path().join(".agent/episodic/AGENT_LEARNINGS.jsonl"))
            .unwrap();
        assert!(log.contains("axum handlers need IntoResponse"), "{log}");
        assert!(log.contains("setup::first_lesson"), "{log}");
        assert!(log.contains("\"source_harness\":\"setup\""), "{log}");
        assert!(log.ends_with('\n'));
    }

    #[test]
    fn star_ask_is_once_per_daemon_home() {
        let home_dir = tempfile::tempdir().unwrap();
        let home = DaemonHome::new(home_dir.path());
        assert!(!star_already_asked(&home));

        let card = star_card(true);
        let mut out = Vec::new();
        write_card_and_mark(&card, &mut out, &home).unwrap();
        let first = String::from_utf8(out).unwrap();
        assert!(
            first.ends_with("  A star there helps others find it.\n"),
            "{first}"
        );
        let path = home.star_asked();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), STAR_ASKED_BODY);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "star-asked is 0600");
        }

        assert!(star_already_asked(&home));
        let again = star_card(false);
        let mut out = Vec::new();
        write_card_and_mark(&again, &mut out, &home).unwrap();
        let second = String::from_utf8(out).unwrap();
        assert!(
            second.ends_with("  Source, docs, issues: https://github.com/botzrDev/dreamd\n"),
            "{second}"
        );
        assert!(!second.contains("A star there"), "{second}");

        std::fs::remove_file(&path).unwrap();
        assert!(!star_already_asked(&home));
    }

    #[test]
    fn a_non_file_at_star_asked_is_left_alone() {
        let home_dir = tempfile::tempdir().unwrap();
        let home = DaemonHome::new(home_dir.path());
        std::fs::create_dir(home.star_asked()).unwrap();
        assert!(star_already_asked(&home));
        mark_star_asked(&home).unwrap();
        assert!(home.star_asked().is_dir());
    }

    #[test]
    fn a_failed_card_write_does_not_mark_the_star() {
        let home_dir = tempfile::tempdir().unwrap();
        let home = DaemonHome::new(home_dir.path());
        let card = star_card(true);
        let err = write_card_and_mark(&card, &mut FailWrite, &home).unwrap_err();
        assert!(!home.star_asked().exists(), "{err}");
    }

    fn star_card(ask_star: bool) -> Card<'static> {
        Card {
            init: InitOutcome::Scaffolded,
            wired: &[],
            habits: &[],
            hook: None,
            harness: Harness::None,
            scope: Scope::Project,
            project_root: Path::new(CARD_ROOT),
            daemon_live: false,
            started_daemon: false,
            lesson: None,
            launcher: Launcher::Binary,
            ask_star,
            commit: None,
        }
    }

    /// A writer that fails on the first byte, so the card write never returns Ok.
    struct FailWrite;

    impl std::io::Write for FailWrite {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("card failed"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}

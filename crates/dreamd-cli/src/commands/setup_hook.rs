//! The Claude Code capture hook that `dreamd setup` installs (DMD-105).
//!
//! Setup merges one PostToolUse entry into the project's
//! `.claude/settings.local.json`: Claude Code runs `dreamd capture --hook
//! claude-code` in the background after each Bash, Edit, MultiEdit and Write
//! call, and the command stores the tool output or the diff as an
//! observation (DMD-101). The local file, not `.claude/settings.json`,
//! because a committed hook would run for every teammate, including those
//! without dreamd.
//!
//! The merge keeps every other key and hook. It finds its own entry by the
//! command's [`HOOK_MARK`], so a rerun changes nothing and a launcher change
//! (binary to npx) rewrites only that command.

use std::path::{Path, PathBuf};

use dreamd_core::io::write_atomic;
use dreamd_core::launcher::Launcher;
use serde_json::{Map, Value};

/// The settings file the hook goes into, relative to the project root.
pub(crate) const SETTINGS_LOCAL: &str = ".claude/settings.local.json";

/// The tools whose calls are captured, as a Claude Code matcher.
pub(crate) const MATCHER: &str = "Bash|Edit|MultiEdit|Write";

/// The part of the hook command that marks the entry as dreamd's.
pub(crate) const HOOK_MARK: &str = "capture --hook claude-code";

/// The `.gitignore` line setup adds when nothing ignores the settings file.
pub(crate) const GITIGNORE_LINE: &str = "/.claude/settings.local.json";

/// The command Claude Code runs, in the launcher's form (BZR-1469).
pub(crate) fn hook_command(launcher: Launcher) -> String {
    launcher.command(HOOK_MARK)
}

/// What the merge does to the settings file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookAction {
    /// The file gains the dreamd entry (and is created if missing).
    Add,
    /// The dreamd entry was there with another command; it is rewritten.
    Update,
    /// The dreamd entry is already exactly what setup writes.
    Unchanged,
}

/// The planned change to the settings file and to `.gitignore`.
#[derive(Debug)]
pub(crate) struct HookPlan {
    pub action: HookAction,
    settings_path: PathBuf,
    settings: Option<String>,
    gitignore_path: PathBuf,
    /// New `.gitignore` bytes, when no line ignores the settings file yet.
    gitignore: Option<String>,
}

impl HookPlan {
    /// Whether this plan adds [`GITIGNORE_LINE`] to `.gitignore`.
    pub(crate) fn adds_gitignore_line(&self) -> bool {
        self.gitignore.is_some()
    }

    /// Write the plan. A no-op for an unchanged file.
    pub(crate) fn apply(&self) -> std::io::Result<()> {
        if let Some(text) = &self.settings {
            if let Some(dir) = self.settings_path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            write_atomic(&self.settings_path, text.as_bytes())?;
        }
        if let Some(text) = &self.gitignore {
            write_atomic(&self.gitignore_path, text.as_bytes())?;
        }
        Ok(())
    }
}

/// Read the project's settings file and `.gitignore` and plan the merge.
/// An unreadable file, a file that is not JSON, or a `hooks` shape that is
/// not what Claude Code reads is an error, and nothing is written.
pub(crate) fn plan_at(project_root: &Path, launcher: Launcher) -> Result<HookPlan, String> {
    let settings_path = project_root.join(SETTINGS_LOCAL);
    let raw = match std::fs::read_to_string(&settings_path) {
        Ok(raw) => Some(raw),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("could not read {SETTINGS_LOCAL}: {e}")),
    };
    let mut doc = match raw.as_deref().map(str::trim) {
        None | Some("") => Value::Object(Map::new()),
        Some(text) => serde_json::from_str::<Value>(text)
            .map_err(|e| format!("{SETTINGS_LOCAL} is not valid JSON ({e})"))?,
    };
    let action = merge(&mut doc, &hook_command(launcher))?;
    let settings = (action != HookAction::Unchanged).then(|| {
        let mut text =
            serde_json::to_string_pretty(&doc).expect("a serde_json::Value always serializes");
        text.push('\n');
        text
    });

    let gitignore_path = project_root.join(".gitignore");
    let current = match std::fs::read_to_string(&gitignore_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("could not read .gitignore: {e}")),
    };
    let gitignore = (!ignores_settings(&current)).then(|| {
        let mut text = current.clone();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(GITIGNORE_LINE);
        text.push('\n');
        text
    });

    Ok(HookPlan {
        action,
        settings_path,
        settings,
        gitignore_path,
        gitignore,
    })
}

/// Whether a `.gitignore` line already ignores the settings file. Only the
/// plain spellings count; anything cleverer gets the explicit line.
fn ignores_settings(gitignore: &str) -> bool {
    gitignore.lines().map(str::trim).any(|line| {
        matches!(
            line,
            "/.claude/settings.local.json"
                | ".claude/settings.local.json"
                | "**/.claude/settings.local.json"
                | "settings.local.json"
                | "/.claude/"
                | ".claude/"
                | "/.claude"
                | ".claude"
        )
    })
}

/// One hook entry, the shape Claude Code reads.
fn dreamd_hook(command: &str) -> Value {
    let mut hook = Map::new();
    hook.insert("type".into(), Value::String("command".into()));
    hook.insert("command".into(), Value::String(command.into()));
    hook.insert("async".into(), Value::Bool(true));
    Value::Object(hook)
}

fn is_dreamd_hook(hook: &Value) -> bool {
    hook.get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| c.contains(HOOK_MARK))
}

/// Merge the dreamd entry into `doc`. Pure, so the rules are unit-tested
/// without a filesystem.
pub(crate) fn merge(doc: &mut Value, command: &str) -> Result<HookAction, String> {
    let root = doc
        .as_object_mut()
        .ok_or_else(|| format!("{SETTINGS_LOCAL} is not a JSON object"))?;
    let hooks = root
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| format!("\"hooks\" in {SETTINGS_LOCAL} is not an object"))?;
    let groups = hooks
        .entry("PostToolUse")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| format!("\"hooks.PostToolUse\" in {SETTINGS_LOCAL} is not an array"))?;

    let want = dreamd_hook(command);
    let found = groups.iter().enumerate().find_map(|(g, group)| {
        let list = group.get("hooks")?.as_array()?;
        list.iter().position(is_dreamd_hook).map(|h| (g, h))
    });
    if let Some((g, h)) = found {
        let group = &mut groups[g];
        // A group the user shares with their own hooks keeps its matcher.
        let ours_alone = group["hooks"].as_array().is_some_and(|l| l.len() == 1);
        let same_matcher = !ours_alone || group_matcher_is(group, MATCHER);
        let hook = &mut group["hooks"][h];
        if *hook == want && same_matcher {
            return Ok(HookAction::Unchanged);
        }
        *hook = want;
        if let (true, Some(obj)) = (ours_alone, group.as_object_mut()) {
            obj.insert("matcher".into(), Value::String(MATCHER.into()));
        }
        return Ok(HookAction::Update);
    }

    let mut group = Map::new();
    group.insert("matcher".into(), Value::String(MATCHER.into()));
    group.insert("hooks".into(), Value::Array(vec![want]));
    groups.push(Value::Object(group));
    Ok(HookAction::Add)
}

fn group_matcher_is(group: &Value, matcher: &str) -> bool {
    group.get("matcher").and_then(Value::as_str) == Some(matcher)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CMD: &str = "dreamd capture --hook claude-code";

    #[test]
    fn adds_to_an_empty_file() {
        let mut doc = json!({});
        assert_eq!(merge(&mut doc, CMD).unwrap(), HookAction::Add);
        assert_eq!(
            doc,
            json!({"hooks": {"PostToolUse": [{
                "matcher": MATCHER,
                "hooks": [{"type": "command", "command": CMD, "async": true}]
            }]}})
        );
    }

    #[test]
    fn keeps_every_other_hook_and_key() {
        let mut doc = json!({
            "permissions": {"allow": ["Bash(ls)"]},
            "hooks": {
                "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "check.sh"}]}],
                "PostToolUse": [{"matcher": "Edit", "hooks": [{"type": "command", "command": "fmt.sh"}]}]
            }
        });
        let before = doc.clone();
        assert_eq!(merge(&mut doc, CMD).unwrap(), HookAction::Add);
        assert_eq!(doc["permissions"], before["permissions"]);
        assert_eq!(doc["hooks"]["PreToolUse"], before["hooks"]["PreToolUse"]);
        let post = doc["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(post.len(), 2);
        assert_eq!(post[0], before["hooks"]["PostToolUse"][0]);
        assert_eq!(post[1]["hooks"][0]["command"], CMD);
    }

    #[test]
    fn rerun_is_unchanged() {
        let mut doc = json!({});
        merge(&mut doc, CMD).unwrap();
        let once = doc.clone();
        assert_eq!(merge(&mut doc, CMD).unwrap(), HookAction::Unchanged);
        assert_eq!(doc, once);
    }

    #[test]
    fn launcher_change_rewrites_only_the_dreamd_command() {
        let mut doc = json!({});
        merge(&mut doc, CMD).unwrap();
        let npx = "npx -y dreamd-mcp capture --hook claude-code";
        assert_eq!(merge(&mut doc, npx).unwrap(), HookAction::Update);
        let post = doc["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(post.len(), 1);
        assert_eq!(post[0]["hooks"][0]["command"], npx);
    }

    #[test]
    fn refuses_shapes_claude_code_does_not_read() {
        for bad in [
            json!([]),
            json!({"hooks": []}),
            json!({"hooks": {"PostToolUse": {}}}),
        ] {
            let mut doc = bad.clone();
            assert!(merge(&mut doc, CMD).is_err(), "{bad} must be refused");
            assert_eq!(doc, bad, "a refusal changes nothing");
        }
    }

    #[test]
    fn gitignore_spellings() {
        assert!(ignores_settings("target/\n.claude/\n"));
        assert!(ignores_settings("/.claude/settings.local.json\n"));
        assert!(!ignores_settings("target/\n.claude/settings.json\n"));
        assert!(!ignores_settings(""));
    }

    #[test]
    fn plan_writes_nothing_until_applied() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan_at(dir.path(), Launcher::Binary).unwrap();
        assert_eq!(plan.action, HookAction::Add);
        assert!(plan.adds_gitignore_line());
        assert!(!dir.path().join(SETTINGS_LOCAL).exists());
        plan.apply().unwrap();
        let again = plan_at(dir.path(), Launcher::Binary).unwrap();
        assert_eq!(again.action, HookAction::Unchanged);
        assert!(!again.adds_gitignore_line());
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".gitignore")).unwrap(),
            "/.claude/settings.local.json\n"
        );
    }

    #[test]
    fn malformed_settings_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
        std::fs::write(dir.path().join(SETTINGS_LOCAL), "{ not json").unwrap();
        let e = plan_at(dir.path(), Launcher::Binary).unwrap_err();
        assert!(e.contains("not valid JSON"), "{e}");
    }
}

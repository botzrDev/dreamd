//! `dreamd setup` at its default scope, `user` (DMD-73): one run wires
//! `~/.claude.json`, `~/.cursor/mcp.json` and a block in
//! `~/.claude/CLAUDE.md`, and writes no project MCP or habit file except the
//! Cursor rule. Every run gets a temp project (`.git` sentinel) and a temp
//! `HOME`, so the real home is never touched.

use std::path::Path;
use std::process::{Command, Output};

fn dreamd_bin() -> &'static str {
    env!("CARGO_BIN_EXE_dreamd")
}

fn project_and_home() -> (tempfile::TempDir, tempfile::TempDir) {
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join(".git")).unwrap();
    let home = tempfile::tempdir().unwrap();
    (project, home)
}

/// `dreamd setup --yes args`, isolated from any real daemon, config or
/// launcher.
fn run_setup(project: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(dreamd_bin())
        .arg("setup")
        .arg("--yes")
        .args(args)
        .current_dir(project)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .env("DREAMD_SOCK", home.join("d.sock"))
        .env("DREAMD_LOG", "off")
        .env_remove("DREAMD_LAUNCHER")
        .output()
        .expect("run dreamd setup")
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "exit={:?}\nstdout={}\nstderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn default_setup_wires_the_user_level_files_and_no_project_config() {
    let (project, home) = project_and_home();
    let (project, home) = (project.path(), home.path());
    let stdout = ok(&run_setup(project, home, &[]));

    let claude: serde_json::Value =
        serde_json::from_str(&read(&home.join(".claude.json"))).unwrap();
    assert_eq!(
        claude["mcpServers"]["dreamd"],
        serde_json::json!({"command": "npx", "args": ["-y", "dreamd-mcp"]})
    );
    let cursor: serde_json::Value =
        serde_json::from_str(&read(&home.join(".cursor/mcp.json"))).unwrap();
    assert_eq!(
        cursor["mcpServers"]["dreamd"],
        claude["mcpServers"]["dreamd"]
    );
    let memory = read(&home.join(".claude/CLAUDE.md"));
    assert!(memory.contains("<!-- dreamd:start -->"), "{memory}");
    assert!(memory.contains("search_nodes"), "{memory}");

    for file in [".mcp.json", ".cursor/mcp.json", "CLAUDE.md", "AGENTS.md"] {
        assert!(
            !project.join(file).exists(),
            "{file} written in the project"
        );
    }
    // Cursor has no user-level rule file, so its rule stays in the project.
    assert!(project.join(".cursor/rules/dreamd-recall.mdc").exists());

    assert!(stdout.contains("scope: user"), "{stdout}");
    assert!(
        stdout.contains("wired        ~/.claude.json  (dreamd"),
        "{stdout}"
    );
    assert!(
        stdout.contains("wired        ~/.cursor/mcp.json  (dreamd"),
        "{stdout}"
    );
    assert!(
        stdout.contains("habit        ~/.claude/CLAUDE.md  (dreamd block)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Remove the \"dreamd\" block from ~/.claude.json and ~/.cursor/mcp.json."),
        "{stdout}"
    );
    assert!(stdout.contains("from ~/.claude/CLAUDE.md."), "{stdout}");
    assert!(
        stdout.contains("Every folder with a .agent/ store now gets dreamd."),
        "{stdout}"
    );
}

#[test]
fn an_existing_claude_json_keeps_every_other_byte_and_a_rerun_changes_nothing() {
    let (project, home) = project_and_home();
    let (project, home) = (project.path(), home.path());
    let before = "{\n  \"numStartups\": 12,\n  \"projects\": {\"/x\": {\"allowedTools\": []}},\n  \"mcpServers\": {\n    \"other\": {\"command\": \"other\"}\n  },\n  \"zeta\": true\n}\n";
    std::fs::write(home.join(".claude.json"), before).unwrap();
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(home.join(".claude/CLAUDE.md"), "# Mine\n\nKeep this.\n").unwrap();

    ok(&run_setup(project, home, &["--harness", "claude"]));
    let after = read(&home.join(".claude.json"));
    assert_eq!(
        after,
        before.replace(
            "\"mcpServers\": {\n",
            "\"mcpServers\": {\"dreamd\":{\"command\":\"npx\",\"args\":[\"-y\",\"dreamd-mcp\"]},\n"
        )
    );
    let memory = read(&home.join(".claude/CLAUDE.md"));
    assert!(memory.starts_with("# Mine\n\nKeep this.\n"), "{memory}");
    assert!(memory.contains("<!-- dreamd:end -->"), "{memory}");
    assert!(!home.join(".cursor/mcp.json").exists());

    let stdout = ok(&run_setup(project, home, &["--harness", "claude"]));
    assert_eq!(read(&home.join(".claude.json")), after);
    assert_eq!(read(&home.join(".claude/CLAUDE.md")), memory);
    assert!(stdout.contains("~/.claude.json already wired"), "{stdout}");
}

#[test]
fn a_malformed_claude_json_is_refused_and_nothing_is_written() {
    let (project, home) = project_and_home();
    let (project, home) = (project.path(), home.path());
    std::fs::write(home.join(".claude.json"), "{ not json").unwrap();
    let out = run_setup(project, home, &[]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("~/.claude.json is not valid JSON"),
        "{stderr}"
    );
    assert_eq!(read(&home.join(".claude.json")), "{ not json");
    assert!(!home.join(".cursor/mcp.json").exists());
    assert!(!project.join(".agent").exists());
}

#[test]
fn dry_run_names_the_user_files_and_writes_nothing() {
    let (project, home) = project_and_home();
    let (project, home) = (project.path(), home.path());
    let stdout = ok(&run_setup(project, home, &["--dry-run"]));
    assert!(
        stdout.contains("dry-run: would create ~/.claude.json"),
        "{stdout}"
    );
    assert!(
        stdout.contains("dry-run: would create ~/.cursor/mcp.json"),
        "{stdout}"
    );
    assert!(
        stdout.contains("dry-run: would merge a dreamd block into ~/.claude/CLAUDE.md"),
        "{stdout}"
    );
    assert!(!home.join(".claude.json").exists());
    assert!(!home.join(".claude").exists());
    assert!(!project.join(".agent").exists());
}

#[test]
fn scope_project_writes_the_project_files_as_before() {
    let (project, home) = project_and_home();
    let (project, home) = (project.path(), home.path());
    ok(&run_setup(project, home, &["--scope", "project"]));
    assert!(project.join(".mcp.json").exists());
    assert!(project.join(".cursor/mcp.json").exists());
    assert!(project.join("CLAUDE.md").exists());
    assert!(!home.join(".claude.json").exists());
    assert!(!home.join(".claude/CLAUDE.md").exists());
}

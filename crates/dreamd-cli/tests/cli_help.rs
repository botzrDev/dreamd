//! WEG-20 — in-process snapshot tests for every published CLI surface.
//!
//! Snapshots, all bound directly to in-process symbols (no subprocess):
//! top-level `--help`, each subcommand `--help` (archive, blame, forget, init, dream, mcp,
//! memory, migrate, doctor, audit, proof, recall, report, salience-drift, score, verify, watch, reset, service,
//! setup, status, uninstall, update, vectors, version), nested `reset workspace --help`,
//! `memory branch|checkout|branches|delete|diff|bisect --help`,
//! `memory bisect start|good|bad|run --help`, and
//! `service install|start|restart|status|uninstall --help`, `vectors enable --help`,
//! plus the WEG-18 version output contract
//! (`VERSION_SHORT` and `render_long()`) and the BZR-1245 deprecation notices
//! (`deprecation::ALL`).
//!
//! Help snapshots are deterministic clap output and use no filters. Version
//! output snapshots carry vergen-baked SHA/date/triple that drift per-build; they go
//! through `with_settings!({ filters => ... }, ...)` to redact those fields.
//! The `\S+` patterns capture the `unknown` tarball-build sentinel identically
//! to real values, so source-tarball builds (renamed `.git`) pass unchanged.
//!
//! Color is forced off on the test-side clap builder. CI has no TTY, but
//! local dev does, and an unforced builder would emit ANSI on developer
//! machines and break shared snapshots.

use clap::{ColorChoice, CommandFactory};
use dreamd::cli::Cli;
use dreamd::commands::deprecation;
use dreamd::commands::version::{render_long, VERSION_SHORT};
use insta::{assert_snapshot, with_settings};

fn top_help() -> String {
    Cli::command()
        .color(ColorChoice::Never)
        .render_long_help()
        .to_string()
}

fn subcommand_help(name: &str) -> String {
    Cli::command()
        .color(ColorChoice::Never)
        .find_subcommand_mut(name)
        .unwrap_or_else(|| panic!("subcommand {name:?} missing from Cli builder"))
        .render_long_help()
        .to_string()
}

fn nested_subcommand_help(parent: &str, child: &str) -> String {
    Cli::command()
        .color(ColorChoice::Never)
        .find_subcommand_mut(parent)
        .unwrap_or_else(|| panic!("subcommand {parent:?} missing from Cli builder"))
        .find_subcommand_mut(child)
        .unwrap_or_else(|| panic!("subcommand {child:?} missing under {parent:?}"))
        .render_long_help()
        .to_string()
}

fn nested2_subcommand_help(parent: &str, child: &str, grandchild: &str) -> String {
    Cli::command()
        .color(ColorChoice::Never)
        .find_subcommand_mut(parent)
        .unwrap_or_else(|| panic!("subcommand {parent:?} missing from Cli builder"))
        .find_subcommand_mut(child)
        .unwrap_or_else(|| panic!("subcommand {child:?} missing under {parent:?}"))
        .find_subcommand_mut(grandchild)
        .unwrap_or_else(|| panic!("subcommand {grandchild:?} missing under {parent:?} {child:?}"))
        .render_long_help()
        .to_string()
}

#[test]
fn snapshot_top_level_help() {
    assert_snapshot!("top_level_help", top_help());
}

#[test]
fn snapshot_init_help() {
    assert_snapshot!("init_help", subcommand_help("init"));
}

#[test]
fn snapshot_archive_help() {
    assert_snapshot!("archive_help", subcommand_help("archive"));
}

#[test]
fn snapshot_dream_help() {
    assert_snapshot!("dream_help", subcommand_help("dream"));
}

#[test]
fn snapshot_mcp_help() {
    assert_snapshot!("mcp_help", subcommand_help("mcp"));
}

#[test]
fn snapshot_migrate_help() {
    assert_snapshot!("migrate_help", subcommand_help("migrate"));
}

#[test]
fn snapshot_doctor_help() {
    assert_snapshot!("doctor_help", subcommand_help("doctor"));
}

#[test]
fn snapshot_recall_help() {
    assert_snapshot!("recall_help", subcommand_help("recall"));
}

#[test]
fn snapshot_blame_help() {
    assert_snapshot!("blame_help", subcommand_help("blame"));
}

#[test]
fn snapshot_forget_help() {
    assert_snapshot!("forget_help", subcommand_help("forget"));
}

#[test]
fn snapshot_salience_drift_help() {
    assert_snapshot!("salience_drift_help", subcommand_help("salience-drift"));
}

#[test]
fn snapshot_score_help() {
    assert_snapshot!("score_help", subcommand_help("score"));
}

#[test]
fn snapshot_watch_help() {
    assert_snapshot!("watch_help", subcommand_help("watch"));
}

#[test]
fn snapshot_holdout_help() {
    assert_snapshot!("holdout_help", subcommand_help("holdout"));
}

#[test]
fn snapshot_report_help() {
    assert_snapshot!("report_help", subcommand_help("report"));
}

#[test]
fn snapshot_proof_help() {
    assert_snapshot!("proof_help", subcommand_help("proof"));
}

#[test]
fn snapshot_audit_help() {
    assert_snapshot!("audit_help", subcommand_help("audit"));
}

#[test]
fn snapshot_audit_export_help() {
    assert_snapshot!(
        "audit_export_help",
        nested_subcommand_help("audit", "export")
    );
}

#[test]
fn snapshot_verify_help() {
    assert_snapshot!("verify_help", subcommand_help("verify"));
}

#[test]
fn snapshot_reset_help() {
    assert_snapshot!("reset_help", subcommand_help("reset"));
}

#[test]
fn snapshot_setup_help() {
    assert_snapshot!("setup_help", subcommand_help("setup"));
}

#[test]
fn snapshot_status_help() {
    assert_snapshot!("status_help", subcommand_help("status"));
}

#[test]
fn snapshot_uninstall_help() {
    assert_snapshot!("uninstall_help", subcommand_help("uninstall"));
}

#[test]
fn snapshot_undo_cycle_help() {
    assert_snapshot!("undo_cycle_help", subcommand_help("undo-cycle"));
}

#[test]
fn snapshot_update_help() {
    assert_snapshot!("update_help", subcommand_help("update"));
}

#[test]
fn snapshot_reset_workspace_help() {
    assert_snapshot!(
        "reset_workspace_help",
        nested_subcommand_help("reset", "workspace")
    );
}

#[test]
fn snapshot_memory_help() {
    assert_snapshot!("memory_help", subcommand_help("memory"));
}

#[test]
fn snapshot_memory_branch_help() {
    assert_snapshot!(
        "memory_branch_help",
        nested_subcommand_help("memory", "branch")
    );
}

#[test]
fn snapshot_memory_checkout_help() {
    assert_snapshot!(
        "memory_checkout_help",
        nested_subcommand_help("memory", "checkout")
    );
}

#[test]
fn snapshot_memory_branches_help() {
    assert_snapshot!(
        "memory_branches_help",
        nested_subcommand_help("memory", "branches")
    );
}

#[test]
fn snapshot_memory_delete_help() {
    assert_snapshot!(
        "memory_delete_help",
        nested_subcommand_help("memory", "delete")
    );
}

#[test]
fn snapshot_memory_diff_help() {
    assert_snapshot!("memory_diff_help", nested_subcommand_help("memory", "diff"));
}

#[test]
fn snapshot_memory_bisect_help() {
    assert_snapshot!(
        "memory_bisect_help",
        nested_subcommand_help("memory", "bisect")
    );
}

#[test]
fn snapshot_memory_bisect_start_help() {
    assert_snapshot!(
        "memory_bisect_start_help",
        nested2_subcommand_help("memory", "bisect", "start")
    );
}

#[test]
fn snapshot_memory_bisect_good_help() {
    assert_snapshot!(
        "memory_bisect_good_help",
        nested2_subcommand_help("memory", "bisect", "good")
    );
}

#[test]
fn snapshot_memory_bisect_bad_help() {
    assert_snapshot!(
        "memory_bisect_bad_help",
        nested2_subcommand_help("memory", "bisect", "bad")
    );
}

#[test]
fn snapshot_memory_bisect_run_help() {
    assert_snapshot!(
        "memory_bisect_run_help",
        nested2_subcommand_help("memory", "bisect", "run")
    );
}

#[test]
fn snapshot_service_help() {
    assert_snapshot!("service_help", subcommand_help("service"));
}

#[test]
fn snapshot_service_install_help() {
    assert_snapshot!(
        "service_install_help",
        nested_subcommand_help("service", "install")
    );
}

#[test]
fn snapshot_service_start_help() {
    assert_snapshot!(
        "service_start_help",
        nested_subcommand_help("service", "start")
    );
}

#[test]
fn snapshot_service_restart_help() {
    assert_snapshot!(
        "service_restart_help",
        nested_subcommand_help("service", "restart")
    );
}

#[test]
fn snapshot_service_status_help() {
    assert_snapshot!(
        "service_status_help",
        nested_subcommand_help("service", "status")
    );
}

#[test]
fn snapshot_service_uninstall_help() {
    assert_snapshot!(
        "service_uninstall_help",
        nested_subcommand_help("service", "uninstall")
    );
}

#[test]
fn snapshot_vectors_help() {
    assert_snapshot!("vectors_help", subcommand_help("vectors"));
}

#[test]
fn snapshot_vectors_enable_help() {
    assert_snapshot!(
        "vectors_enable_help",
        nested_subcommand_help("vectors", "enable")
    );
}

/// BZR-1245: the eight deprecation notices are a stable interface; scripts
/// may match them on stderr.
#[test]
fn snapshot_deprecation_notices() {
    assert_snapshot!("deprecation_notices", deprecation::ALL.join("\n"));
}

#[test]
fn snapshot_version_help() {
    assert_snapshot!("version_help", subcommand_help("version"));
}

#[test]
fn snapshot_version_short() {
    with_settings!({
        filters => vec![
            (r"\(\S+ build:", "([sha] build:"),
            (r"build:\S+", "build:[date]"),
            (r"target:\S+", "target:[target]"),
            (r"vectors:\s*(?:on|off)", "vectors:[state]"),
        ]
    }, {
        assert_snapshot!("version_short", VERSION_SHORT);
    });
}

#[test]
fn snapshot_version_long() {
    with_settings!({
        filters => vec![
            (r"commit:\s+\S+", "commit:  [sha]"),
            (r"built:\s+\S+",  "built:   [date]"),
            (r"target:\s+\S+", "target:  [target]"),
            (r"vectors:\s*(?:on|off)", "vectors:[state]"),
        ]
    }, {
        assert_snapshot!("version_long", render_long());
    });
}

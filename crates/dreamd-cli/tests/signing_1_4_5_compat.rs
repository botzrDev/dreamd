//! `dreamd verify` accepts the proof, forget receipt and audit bundle that
//! dreamd 1.4.5 signed with ed25519-dalek 2.2, after the move to
//! ed25519-dalek 3 (RUSTSEC-2026-0620). The fixture is
//! `crates/dreamd-core/tests/fixtures/signing-1.4.5/`; see
//! `crates/dreamd-core/tests/signing_1_4_5_compat.rs` for how it was made.
//! `verify` is read only, so it runs on the fixture in place.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// The 1.4.5 test key's public key and id.
const PUBLIC_KEY: &str = "9a8f34c90a36572c1eb320c22b4bc27ecdfed6ab8c053f523fdeac2e45838bc6";
const KEY_ID: &str = "e320b79e22d0e73d";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../dreamd-core/tests/fixtures/signing-1.4.5")
}

fn verify(args: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    Command::new(env!("CARGO_BIN_EXE_dreamd"))
        .current_dir(cwd.path())
        .arg("verify")
        .args(args)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("xdg"))
        .env("DREAMD_SOCK", home.path().join("d.sock"))
        .env("DREAMD_LOG", "off")
        .env_remove("DREAMD_LAUNCHER")
        .env_remove("DREAMD_LOG_FORMAT")
        .stdin(Stdio::null())
        .output()
        .expect("run dreamd verify")
}

fn ok(args: &[&str]) -> String {
    let out = verify(args);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{args:?}\nstdout={stdout}\nstderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.trim_end().ends_with("verify: ok"), "{stdout}");
    stdout
}

#[test]
fn verify_accepts_the_1_4_5_audit_bundle() {
    let bundle = fixtures().join("bundle");
    let out = ok(&["--bundle", bundle.to_str().unwrap(), "--key", PUBLIC_KEY]);
    assert!(
        out.contains("stored_roots=3 signed_roots=3 removals=1"),
        "{out}"
    );
    assert!(out.contains(&format!("key={KEY_ID}")), "{out}");
}

#[test]
fn verify_accepts_the_1_4_5_proof_and_receipt_against_the_store() {
    let bundle = fixtures().join("bundle");
    let receipt = bundle.join("receipts/receipt.json");
    let proof = fixtures().join("proof.json");
    let out = ok(&[
        "--store",
        bundle.to_str().unwrap(),
        "--key",
        PUBLIC_KEY,
        receipt.to_str().unwrap(),
        proof.to_str().unwrap(),
    ]);
    assert!(out.contains("verify: ok receipt="), "{out}");
    assert!(out.contains("verify: ok proof="), "{out}");
}

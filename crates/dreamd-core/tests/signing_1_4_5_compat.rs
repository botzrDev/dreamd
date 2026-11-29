//! Records signed by dreamd 1.4.5 still verify after the signing library
//! moves to ed25519-dalek 3 (RUSTSEC-2026-0620 is in curve25519-dalek 4).
//!
//! `tests/fixtures/signing-1.4.5/` was written by the 1.4.5 binary, built
//! with ed25519-dalek 2.2: `dreamd init`, two `dream --no-llm` cycles, a
//! `forget --proof`, a `proof` and an `audit export`. It holds the audit
//! bundle (stored roots, removal records, the forget receipt, the ledger and
//! the manifest), a membership proof, and the throwaway test key that signed
//! them. The files are byte-for-byte as written and must not be edited or
//! regenerated: they stand for stores users already have.
//!
//! Two checks: every 1.4.5 signature still verifies (strict Ed25519), and the
//! same key signing the same bytes today gives the same signature bytes, so
//! records signed after the upgrade cannot be told apart from those before.

use std::fs;
use std::path::{Path, PathBuf};

use dreamd_core::proof::{self, Proof};
use dreamd_core::provenance::{
    parse_stored_roots, verify_removals_in, verify_roots_in, ProvenanceFiles, RemovalLine,
};
use dreamd_core::signing::{check_object, Check, ProvenanceKey};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/signing-1.4.5")
}

fn bundle() -> PathBuf {
    fixtures().join("bundle")
}

fn key() -> ProvenanceKey {
    ProvenanceKey::load(&fixtures().join("provenance_key.json")).expect("the 1.4.5 test key loads")
}

/// The test key's id, as 1.4.5 printed it (`key=` in `dreamd audit export`).
const KEY_ID: &str = "e320b79e22d0e73d";

fn lines(path: &Path) -> Vec<Vec<u8>> {
    fs::read(path)
        .unwrap()
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

#[test]
fn the_1_4_5_key_file_loads_and_derives_the_same_public_key() {
    // `load` rejects a file whose public key does not match its seed, so this
    // also checks the seed-to-public-key derivation did not change.
    let key = key();
    assert_eq!(dreamd_core::signing::key_id(key.public_key_hex()), KEY_ID);
}

#[test]
fn stored_roots_signed_by_1_4_5_verify_and_re_sign_to_the_same_bytes() {
    let report = verify_roots_in(&ProvenanceFiles::in_dir(&bundle())).unwrap();
    assert!(report.faults.is_empty(), "{:?}", report.faults);
    assert!(report.corrupt_lines.is_empty());
    assert_eq!(report.stored, 3);
    assert_eq!(report.signed, 3);
    assert_eq!(report.key_ids, vec![KEY_ID.to_owned()]);

    let key = key();
    let (stored, _) = parse_stored_roots(&fs::read(bundle().join("roots.jsonl")).unwrap());
    assert_eq!(stored.len(), 3);
    for (line, root) in stored {
        let sig = root.signature.clone().expect("signed");
        assert!(
            sig.verifies(&root.signed_bytes()),
            "roots.jsonl line {line}"
        );
        assert_eq!(
            key.sign(&root.signed_bytes()),
            sig,
            "roots.jsonl line {line}"
        );
    }
}

#[test]
fn removal_records_signed_by_1_4_5_verify_and_re_sign_to_the_same_bytes() {
    let report = verify_removals_in(&ProvenanceFiles::in_dir(&bundle())).unwrap();
    assert!(report.is_ok(), "{:?}", report.faults);
    assert_eq!(report.records.len(), 1);

    let key = key();
    for raw in lines(&bundle().join("removals.jsonl")) {
        let record: RemovalLine = serde_json::from_slice(&raw).unwrap();
        let sig = record.signature.clone().expect("signed");
        assert!(sig.verifies(&record.signed_bytes()));
        assert_eq!(key.sign(&record.signed_bytes()), sig);
        assert_eq!(
            check_object(&raw),
            Check::Valid {
                key_id: KEY_ID.to_owned()
            }
        );
    }
}

#[test]
fn a_forget_receipt_signed_by_1_4_5_verifies_and_re_signs_to_the_same_bytes() {
    let receipt = fs::read(bundle().join("receipts/receipt.json")).unwrap();
    assert_eq!(
        check_object(&receipt),
        Check::Valid {
            key_id: KEY_ID.to_owned()
        }
    );
    // `sign_object` over the receipt without its signature rebuilds the file.
    let text = std::str::from_utf8(&receipt).unwrap();
    let cut = text.rfind(",\"signature\":").unwrap();
    let unsigned = format!("{}}}", &text[..cut]);
    let resigned = dreamd_core::signing::sign_object(&key(), unsigned.as_bytes());
    assert_eq!(
        resigned,
        receipt.strip_suffix(b"\n").unwrap_or(&receipt),
        "re-signed receipt differs from the 1.4.5 one"
    );

    // One changed byte still fails.
    let edited = text.replacen("\"removed\":true", "\"removed\":false", 1);
    assert!(matches!(
        check_object(edited.as_bytes()),
        Check::Invalid { .. }
    ));
}

#[test]
fn a_proof_written_by_1_4_5_checks() {
    let proof: Proof =
        serde_json::from_slice(&fs::read(fixtures().join("proof.json")).unwrap()).unwrap();
    let public_key = proof::check(&proof).expect("the 1.4.5 proof checks");
    assert_eq!(public_key, key().public_key_hex());

    let mut tampered = proof;
    tampered.stored_root.at = "2026-11-30T00:00:00Z".into();
    assert_eq!(
        proof::check(&tampered),
        Err(proof::ProofFault::BadSignature)
    );
}

#[test]
fn the_1_4_5_audit_bundle_checks() {
    let report = dreamd_core::audit::check(&bundle()).unwrap();
    assert!(report.faults.is_empty(), "{:?}", report.faults);
    assert!(report.manifest.is_some());
    assert_eq!(report.receipts.len(), 1);
}

use super::*;
use crate::provenance::{Kind, Ledger};

const NOW: i64 = 1_796_000_000;

/// A store folder, a key, and a ledger that signs with it.
struct Fixture {
    _tmp: tempfile::TempDir,
    store: PathBuf,
    key_path: PathBuf,
    ledger: Ledger,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("provenance");
        fs::create_dir_all(&store).unwrap();
        let key_path = tmp.path().join("provenance_key.json");
        let ledger = Ledger::open_signed(store.join(LEDGER_FILE_NAME), key_path.clone());
        Self {
            _tmp: tmp,
            store,
            key_path,
            ledger,
        }
    }

    fn files(&self) -> ProvenanceFiles {
        ProvenanceFiles::in_dir(&self.store)
    }

    fn key(&self) -> ProvenanceKey {
        ProvenanceKey::load_or_create(&self.key_path).expect("key")
    }

    /// Two edges, two label lines, a stored root, a removal record, and a
    /// root covering it.
    fn with_history(self) -> Self {
        let a = "evt_01ARZ3NDEKTSV4RRFFQ69G5FA0".to_owned();
        let b = "evt_01ARZ3NDEKTSV4RRFFQ69G5FA1".to_owned();
        let mut labels = crate::labels::LabelLog::new(self.store.join(LABELS_FILE_NAME));
        for id in [&a, &b] {
            let line = crate::labels::AppendEvidence::in_process().line(
                id,
                "2026-11-30T00:00:00Z".into(),
                "claude-code",
            );
            labels.append(&line).unwrap();
        }
        // DMD-129: one review decision, covered by both roots.
        fs::write(
            self.store.join(REVIEW_FILE_NAME),
            "{\"schema_version\":\"review/1.0\",\"at\":\"2026-11-30T00:00:00Z\",\
             \"decision\":\"held\",\"lesson_id\":\"lsn_x\",\"body_sha256\":\"00\",\
             \"label\":\"unknown\",\"rank\":0}\n",
        )
        .unwrap();
        self.ledger
            .append(&[
                (Kind::IndexDoc, a.clone(), a.clone()),
                (Kind::IndexDoc, b.clone(), b),
            ])
            .unwrap();
        self.ledger.record_root(NOW).unwrap();
        let roots = fs::read(self.store.join(ROOTS_FILE_NAME)).unwrap();
        let (stored, _) = provenance::parse_stored_roots(&roots);
        let root = stored.last().unwrap().1.root.clone();
        self.ledger
            .record_removal(
                NOW + 1,
                &a,
                &root,
                &"ab".repeat(32),
                crate::labels::Label::LocalUnverified,
            )
            .unwrap();
        self.ledger.record_root(NOW + 2).unwrap();
        self
    }

    fn export_to(&self, out: &Path) -> ExportSummary {
        export(&self.files(), out, &[], Some(&self.key()), NOW + 10).expect("export")
    }
}

fn reasons(report: &BundleReport) -> Vec<(&'static str, String)> {
    report
        .faults
        .iter()
        .map(|(f, p)| (f.as_str(), p.clone()))
        .collect()
}

#[test]
fn an_exported_bundle_checks_clean_and_matches_the_store() {
    let fx = Fixture::new().with_history();
    let out = tempfile::tempdir().unwrap();
    let bundle = out.path().join("bundle");
    let summary = fx.export_to(&bundle);

    assert_eq!(summary.ledger_lines, 2);
    assert_eq!(summary.stored_roots, 2);
    assert_eq!(summary.removals, 1);
    assert_eq!(summary.labels, 2);
    assert_eq!(summary.review, 1);
    assert_eq!(summary.roots_dropped, 0);
    let m = &summary.manifest;
    assert_eq!(m.schema_version, BUNDLE_SCHEMA_VERSION);
    assert_eq!(m.created_at, "2026-11-30T00:53:30Z");
    assert_eq!(m.uncovered_ledger_lines, 0);
    assert_eq!(m.key_ids, vec![key_id(fx.key().public_key_hex())]);
    assert!(m.signature.is_some());
    let paths: Vec<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "README.txt",
            "labels.jsonl",
            "ledger.jsonl",
            "removals.jsonl",
            "review.jsonl",
            "roots.jsonl"
        ]
    );

    for name in [
        LEDGER_FILE_NAME,
        ROOTS_FILE_NAME,
        REMOVALS_FILE_NAME,
        LABELS_FILE_NAME,
        REVIEW_FILE_NAME,
    ] {
        assert_eq!(
            fs::read(bundle.join(name)).unwrap(),
            fs::read(fx.store.join(name)).unwrap(),
            "{name}"
        );
    }
    let report = check(&bundle).unwrap();
    assert!(report.faults.is_empty(), "{:?}", report.faults);
    assert_eq!(report.manifest.as_ref(), Some(m));

    // The store checks pass on the copy as well.
    let copy = ProvenanceFiles::in_dir(&bundle);
    assert!(provenance::verify_roots_in(&copy).unwrap().is_ok());
    assert!(provenance::verify_removals_in(&copy).unwrap().is_ok());
    let labels = crate::labels::verify_labels_in(&copy.labels).unwrap();
    assert!(labels.is_ok(), "{labels:?}");
    assert_eq!(labels.entries.len(), 2);
}

#[test]
fn a_root_stored_after_the_labels_were_read_is_left_out() {
    // DMD-252: label lines are appended on every write, so a root stored
    // while the export reads can cover lines the copy does not hold.
    let fx = Fixture::new().with_history();
    let labels_len = fs::read(fx.store.join(LABELS_FILE_NAME)).unwrap().len() as u64;
    let roots = fs::read(fx.store.join(ROOTS_FILE_NAME)).unwrap();
    let (stored, _) = provenance::parse_stored_roots(&roots);
    let mut newer = stored.last().unwrap().1.clone();
    newer.labels_bytes = Some(labels_len + 10);
    newer.signature = None;
    let mut roots = roots.clone();
    roots.extend(serde_json::to_vec(&newer).unwrap());
    roots.push(b'\n');
    fs::write(fx.store.join(ROOTS_FILE_NAME), &roots).unwrap();

    let out = tempfile::tempdir().unwrap();
    let bundle = out.path().join("b");
    let summary = fx.export_to(&bundle);
    assert_eq!(summary.roots_dropped, 1);
    let copy = ProvenanceFiles::in_dir(&bundle);
    assert!(provenance::verify_roots_in(&copy).unwrap().is_ok());
}

#[test]
fn deleting_the_label_lines_from_a_bundle_is_caught_twice() {
    // The manifest lists labels.jsonl, and the signed roots cover its bytes.
    // (A 1.4.6 to 1.5 bundle has no labels.jsonl and 1.1 roots that cover
    // none: tests/signing_1_4_5_compat.rs checks one.)
    let fx = Fixture::new().with_history();
    let out = tempfile::tempdir().unwrap();
    let bundle = out.path().join("b");
    fx.export_to(&bundle);
    fs::remove_file(bundle.join(LABELS_FILE_NAME)).unwrap();
    assert_eq!(
        reasons(&check(&bundle).unwrap()),
        [("missing_file", LABELS_FILE_NAME.to_owned())]
    );
    let reasons: Vec<_> = provenance::verify_roots_in(&ProvenanceFiles::in_dir(&bundle))
        .unwrap()
        .faults
        .into_iter()
        .map(|f| f.reason)
        .collect();
    assert_eq!(reasons, [provenance::RootMismatch::LabelsShorter; 2]);
}

#[test]
fn an_edited_review_decision_in_a_bundle_is_caught() {
    // DMD-129: the manifest lists review.jsonl, and the signed roots cover it.
    let fx = Fixture::new().with_history();
    let out = tempfile::tempdir().unwrap();
    let bundle = out.path().join("b");
    fx.export_to(&bundle);
    let text = fs::read_to_string(bundle.join(REVIEW_FILE_NAME)).unwrap();
    fs::write(
        bundle.join(REVIEW_FILE_NAME),
        text.replace("\"held\"", "\"gone\""),
    )
    .unwrap();
    assert_eq!(
        reasons(&check(&bundle).unwrap()),
        [("file_changed", REVIEW_FILE_NAME.to_owned())]
    );
    let reasons: Vec<_> = provenance::verify_roots_in(&ProvenanceFiles::in_dir(&bundle))
        .unwrap()
        .faults
        .into_iter()
        .map(|f| f.reason)
        .collect();
    assert_eq!(reasons, [provenance::RootMismatch::ReviewChanged; 2]);
}

#[test]
fn each_change_to_a_bundle_is_its_own_fault() {
    let fx = Fixture::new().with_history();
    let out = tempfile::tempdir().unwrap();

    let b = out.path().join("edited");
    fx.export_to(&b);
    let ledger = fs::read_to_string(b.join(LEDGER_FILE_NAME)).unwrap();
    fs::write(b.join(LEDGER_FILE_NAME), ledger.replacen("FA0", "FA2", 1)).unwrap();
    assert_eq!(
        reasons(&check(&b).unwrap()),
        [("file_changed", "ledger.jsonl".to_owned())]
    );

    let b = out.path().join("missing");
    fx.export_to(&b);
    fs::remove_file(b.join(REMOVALS_FILE_NAME)).unwrap();
    assert_eq!(
        reasons(&check(&b).unwrap()),
        [("missing_file", "removals.jsonl".to_owned())]
    );

    let b = out.path().join("extra");
    fx.export_to(&b);
    fs::create_dir(b.join("more")).unwrap();
    fs::write(b.join("more/notes.txt"), b"hi\n").unwrap();
    assert_eq!(
        reasons(&check(&b).unwrap()),
        [("unlisted_file", "more/notes.txt".to_owned())]
    );

    let b = out.path().join("resigned");
    fx.export_to(&b);
    let mut m: Manifest =
        serde_json::from_slice(&fs::read(b.join(MANIFEST_FILE_NAME)).unwrap()).unwrap();
    m.uncovered_ledger_lines = 7;
    fs::write(b.join(MANIFEST_FILE_NAME), m.to_line()).unwrap();
    assert_eq!(
        reasons(&check(&b).unwrap()),
        [("bad_signature", String::new())]
    );
    m.signature = None;
    fs::write(b.join(MANIFEST_FILE_NAME), m.to_line()).unwrap();
    assert_eq!(
        reasons(&check(&b).unwrap()),
        [("unsigned_manifest", String::new())]
    );

    let b = out.path().join("escape");
    fx.export_to(&b);
    let mut m: Manifest =
        serde_json::from_slice(&fs::read(b.join(MANIFEST_FILE_NAME)).unwrap()).unwrap();
    m.files[0].path = "../README.txt".to_owned();
    m.signature = Some(fx.key().sign(&m.signed_bytes()));
    fs::write(b.join(MANIFEST_FILE_NAME), m.to_line()).unwrap();
    assert_eq!(
        reasons(&check(&b).unwrap()),
        [
            ("bad_path", "../README.txt".to_owned()),
            ("unlisted_file", "README.txt".to_owned())
        ]
    );

    let b = out.path().join("no-manifest");
    fx.export_to(&b);
    fs::remove_file(b.join(MANIFEST_FILE_NAME)).unwrap();
    assert_eq!(
        reasons(&check(&b).unwrap()),
        [("no_manifest", String::new())]
    );
    fs::write(b.join(MANIFEST_FILE_NAME), b"{\"schema_version\":\"x\"}\n").unwrap();
    assert_eq!(
        reasons(&check(&b).unwrap()),
        [("wrong_schema", String::new())]
    );
}

#[test]
fn torn_lines_and_roots_newer_than_the_read_are_left_out() {
    let fx = Fixture::new().with_history();
    let store_ledger = fs::read(fx.store.join(LEDGER_FILE_NAME)).unwrap();
    let removals_len = fs::read(fx.store.join(REMOVALS_FILE_NAME)).unwrap().len() as u64;
    let roots = fs::read(fx.store.join(ROOTS_FILE_NAME)).unwrap();
    let (stored, _) = provenance::parse_stored_roots(&roots);

    // A root stored after the removals were read covers more of them, and
    // a torn ledger line is half written.
    let mut newer = stored.last().unwrap().1.clone();
    newer.removals_bytes = Some(removals_len + 10);
    newer.signature = None;
    let mut roots = roots.clone();
    roots.extend(serde_json::to_vec(&newer).unwrap());
    roots.push(b'\n');
    fs::write(fx.store.join(ROOTS_FILE_NAME), &roots).unwrap();
    let mut ledger = store_ledger.clone();
    ledger.extend_from_slice(b"{\"schema_version\":\"prov");
    fs::write(fx.store.join(LEDGER_FILE_NAME), &ledger).unwrap();

    let out = tempfile::tempdir().unwrap();
    let bundle = out.path().join("b");
    let summary = fx.export_to(&bundle);
    assert_eq!(summary.roots_dropped, 1);
    assert_eq!(summary.stored_roots, 2);
    assert_eq!(
        fs::read(bundle.join(LEDGER_FILE_NAME)).unwrap(),
        store_ledger
    );
    assert!(check(&bundle).unwrap().faults.is_empty());
    let copy = ProvenanceFiles::in_dir(&bundle);
    assert!(provenance::verify_roots_in(&copy).unwrap().is_ok());
}

#[test]
fn ledger_lines_after_the_newest_root_are_counted() {
    let fx = Fixture::new().with_history();
    let c = "evt_01ARZ3NDEKTSV4RRFFQ69G5FA3".to_owned();
    fx.ledger.append(&[(Kind::IndexDoc, c.clone(), c)]).unwrap();
    let out = tempfile::tempdir().unwrap();
    let summary = fx.export_to(&out.path().join("b"));
    assert_eq!(summary.ledger_lines, 3);
    assert_eq!(summary.manifest.uncovered_ledger_lines, 1);
}

#[test]
fn receipts_are_listed_and_checked_before_anything_is_written() {
    let fx = Fixture::new().with_history();
    let out = tempfile::tempdir().unwrap();
    let receipt = out.path().join("receipt.json");
    fs::write(
        &receipt,
        b"{\"schema_version\":\"forget-receipt/1.2\",\"event_id\":\"evt_01ARZ3NDEKTSV4RRFFQ69G5FA0\"}\n",
    )
    .unwrap();
    let bundle = out.path().join("b");
    let summary = export(
        &fx.files(),
        &bundle,
        std::slice::from_ref(&receipt),
        Some(&fx.key()),
        NOW,
    )
    .unwrap();
    assert_eq!(summary.receipts, 1);
    let report = check(&bundle).unwrap();
    assert!(report.faults.is_empty(), "{:?}", report.faults);
    assert_eq!(report.receipts, [bundle.join("receipts/receipt.json")]);

    let junk = out.path().join("junk.json");
    fs::write(&junk, b"{\"schema_version\":\"provenance-proof/1.0\"}\n").unwrap();
    let not_written = out.path().join("c");
    assert!(matches!(
        export(&fx.files(), &not_written, &[junk], None, NOW),
        Err(ExportError::NotAReceipt(_))
    ));
    assert!(!not_written.exists());

    assert!(matches!(
        export(&fx.files(), &bundle, &[], None, NOW),
        Err(ExportError::OutNotEmpty(_))
    ));
}

#[test]
fn an_empty_store_has_nothing_to_export_and_no_key_leaves_it_unsigned() {
    let tmp = tempfile::tempdir().unwrap();
    let files = ProvenanceFiles::in_dir(tmp.path());
    assert!(matches!(
        export(&files, &tmp.path().join("b"), &[], None, NOW),
        Err(ExportError::NothingToExport)
    ));

    let fx = Fixture::new().with_history();
    let bundle = tmp.path().join("unsigned");
    let summary = export(&fx.files(), &bundle, &[], None, NOW).unwrap();
    assert!(summary.manifest.signature.is_none());
    assert_eq!(
        reasons(&check(&bundle).unwrap()),
        [("unsigned_manifest", String::new())]
    );
}

#[test]
fn the_bundle_never_holds_memory_content() {
    let fx = Fixture::new().with_history();
    let out = tempfile::tempdir().unwrap();
    let bundle = out.path().join("b");
    let summary = fx.export_to(&bundle);
    let mut on_disk = BTreeSet::new();
    walk(&bundle, "", &mut on_disk).unwrap();
    let expected: BTreeSet<String> = summary
        .manifest
        .files
        .iter()
        .map(|f| f.path.clone())
        .chain([MANIFEST_FILE_NAME.to_owned()])
        .collect();
    assert_eq!(on_disk, expected);
    assert!(on_disk
        .iter()
        .all(|p| !p.contains("episodic") && !p.contains("semantic")));
}

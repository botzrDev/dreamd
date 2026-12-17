use super::*;

fn store() -> (tempfile::TempDir, AgentRoot) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".agent")).unwrap();
    let root = AgentRoot::new(dir.path());
    (dir, root)
}

fn claim(key: &ClientKey, counter: u64, body: &str) -> ClientClaim {
    ClientClaim {
        auth: ClientAuth {
            client_id: key.client_id.clone(),
            counter,
            mac: key.mac(counter, body),
        },
        body_sha256: body.to_owned(),
    }
}

#[test]
fn hmac_matches_rfc_4231() {
    assert_eq!(
        hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    assert_eq!(
        hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    // A key longer than the block is hashed first.
    assert_eq!(
        hex(&hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
}

#[test]
fn names_and_ids_are_checked() {
    for good in ["claude-code", "cursor", "a", "codex_1.2", &"x".repeat(64)] {
        assert!(valid_name(good), "{good}");
    }
    for bad in ["", "has space", "slash/name", "../up", &"x".repeat(65), "é"] {
        assert!(!valid_name(bad), "{bad}");
    }
    assert!(valid_id("cli_0123456789abcdef"));
    for bad in [
        "cli_0123456789ABCDEF",
        "cli_0123",
        "cli_../../../../etc/pw",
        "evt_0123456789abcdef",
        "",
    ] {
        assert!(!valid_id(bad), "{bad}");
    }
}

#[test]
fn register_writes_a_private_key_and_a_log_line() {
    let (_dir, root) = store();
    let key = register(&root, "claude-code", 1_765_000_000).unwrap();
    assert!(valid_id(&key.client_id), "{}", key.client_id);
    let path = key_file(&root, &key.client_id);
    let raw = fs::read_to_string(&path).unwrap();
    assert!(raw.contains("\"schema_version\":\"client-key/1.0\""));
    assert!(raw.contains("\"name\":\"claude-code\""));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let log = read_log(&root).unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].action, ClientAction::Register);
    assert_eq!(log[0].client_id, key.client_id);
    let log_raw = fs::read_to_string(root.clients_dir().join(CLIENT_LOG_FILE_NAME)).unwrap();
    assert!(!log_raw.contains("\"key\""), "the log never holds a key");
    assert!(!format!("{key:?}").contains(&hex(&key.key)));
    let read = read_key(&root, &key.client_id).unwrap().unwrap();
    assert_eq!(read.key, key.key);
}

#[test]
fn register_refuses_a_taken_name_and_a_missing_store() {
    let (_dir, root) = store();
    let first = register(&root, "cursor", 0).unwrap();
    match register(&root, "cursor", 0) {
        Err(ClientError::NameTaken { client_id, .. }) => assert_eq!(client_id, first.client_id),
        other => panic!("{other:?}"),
    }
    // Revoked, the name is free again, under a new id and key.
    revoke(&root, "cursor", 1).unwrap();
    let second = register(&root, "cursor", 2).unwrap();
    assert_ne!(second.client_id, first.client_id);
    assert!(matches!(
        register(&root, "bad name", 0),
        Err(ClientError::BadName(_))
    ));
    let none = tempfile::tempdir().unwrap();
    assert!(matches!(
        register(&AgentRoot::new(none.path()), "x", 0),
        Err(ClientError::NoStore(_))
    ));
}

#[test]
fn revoke_logs_and_deletes_the_key() {
    let (_dir, root) = store();
    let key = register(&root, "codex", 0).unwrap();
    let info = revoke(&root, &key.client_id, 5).unwrap();
    assert_eq!(info.revoked_at.as_deref(), Some("1970-01-01T00:00:05Z"));
    assert!(!key_file(&root, &key.client_id).exists());
    let log = read_log(&root).unwrap();
    assert_eq!(log.last().unwrap().action, ClientAction::Revoke);
    assert!(find_active(&root, "codex").unwrap().is_none());
    assert!(matches!(
        revoke(&root, "codex", 6),
        Err(ClientError::NotFound(_))
    ));
    let listed = list(&root).unwrap();
    assert_eq!(listed.len(), 1);
    assert!(!listed[0].is_active());
}

#[test]
fn the_verifier_accepts_valid_fresh_macs_only() {
    let (_dir, root) = store();
    let key = register(&root, "claude-code", 0).unwrap();
    let body = sha256_hex(b"body");
    let mut v = ClientVerifier::load(&root);

    let ok = v.verify(&claim(&key, 10, &body));
    assert_eq!(ok.check, ClientCheck::Ok);
    assert_eq!(ok.name.as_deref(), Some("claude-code"));

    // The same counter again, or a lower one: replayed.
    assert_eq!(
        v.verify(&claim(&key, 10, &body)).check,
        ClientCheck::Replayed
    );
    assert_eq!(
        v.verify(&claim(&key, 9, &body)).check,
        ClientCheck::Replayed
    );

    // A MAC over another body, or a tampered MAC: invalid, and the counter
    // does not move.
    let mut other = claim(&key, 11, &sha256_hex(b"other"));
    other.body_sha256 = body.clone();
    assert_eq!(v.verify(&other).check, ClientCheck::Invalid);
    let mut tampered = claim(&key, 11, &body);
    tampered.auth.mac = "0".repeat(64);
    assert_eq!(v.verify(&tampered).check, ClientCheck::Invalid);
    assert_eq!(v.verify(&claim(&key, 11, &body)).check, ClientCheck::Ok);

    // Upper-case hex is the same MAC.
    let mut upper = claim(&key, 12, &body);
    upper.auth.mac = upper.auth.mac.to_uppercase();
    assert_eq!(v.verify(&upper).check, ClientCheck::Ok);

    // An id with no key file: unknown_client. A path-like id never names a
    // file.
    let mut unknown = claim(&key, 13, &body);
    unknown.auth.client_id = "cli_ffffffffffffffff".into();
    assert_eq!(v.verify(&unknown).check, ClientCheck::UnknownClient);
    unknown.auth.client_id = "../../project_token".into();
    assert_eq!(v.verify(&unknown).check, ClientCheck::UnknownClient);

    // Revoked: the key is gone, and the log says why.
    revoke(&root, "claude-code", 1).unwrap();
    let revoked = v.verify(&claim(&key, 20, &body));
    assert_eq!(revoked.check, ClientCheck::Revoked);
}

#[test]
fn the_verifier_reads_accepted_counters_back_from_labels() {
    let (_dir, root) = store();
    let key = register(&root, "claude-code", 0).unwrap();
    let body = sha256_hex(b"b");
    let mut evidence = crate::labels::AppendEvidence::in_process();
    evidence.client = Some(Box::new(ClientEvidence {
        client_id: key.client_id.clone(),
        name: Some(key.name.clone()),
        counter: 500,
        check: ClientCheck::Ok,
    }));
    let mut log = crate::labels::LabelLog::new(root.provenance_labels());
    log.append(&evidence.line("evt_a", "t".into(), "claude-code"))
        .unwrap();

    let mut v = ClientVerifier::load(&root);
    assert_eq!(
        v.verify(&claim(&key, 500, &body)).check,
        ClientCheck::Replayed
    );
    assert_eq!(v.verify(&claim(&key, 501, &body)).check, ClientCheck::Ok);
}

#[test]
fn the_signer_signs_with_rising_counters_and_skips_unknown_clients() {
    let (_dir, root) = store();
    let unsigned = ClientSigner::new(root.clone(), "cursor");
    assert!(unsigned.sign("h").is_none());

    // Registered after the signer was made: picked up on the next append.
    let key = register(&root, "cursor", 0).unwrap();
    let a = unsigned.sign("h").unwrap();
    let b = unsigned.sign("h").unwrap();
    assert_eq!(a.client_id, key.client_id);
    assert!(b.counter > a.counter);
    assert_eq!(a.mac, key.mac(a.counter, "h"));

    let mut v = ClientVerifier::load(&root);
    for auth in [a, b] {
        let checked = v.verify(&ClientClaim {
            auth,
            body_sha256: "h".into(),
        });
        assert_eq!(checked.check, ClientCheck::Ok);
    }
    // By id works too.
    let by_id = ClientSigner::new(root.clone(), key.client_id.clone());
    assert!(by_id.sign("h").is_some());
}

#[test]
fn the_body_hash_ignores_client_auth_and_covers_everything_else() {
    let req = crate::ingress::LearnRequest {
        x_source: None,
        pain: 5.0,
        importance: 5.0,
        pinned: false,
        skill_action: "rust::x".into(),
        source_harness: "claude-code".into(),
        content: "c".into(),
        client_dedup_key: None,
        trust_cap: None,
        content_origin: None,
        client_auth: None,
    };
    let bare = body_sha256(&req);
    let mut signed = req.clone();
    signed.client_auth = Some(ClientAuth {
        client_id: "cli_0123456789abcdef".into(),
        counter: 1,
        mac: "00".into(),
    });
    assert_eq!(body_sha256(&signed), bare);
    let mut changed = req.clone();
    changed.content = "d".into();
    assert_ne!(body_sha256(&changed), bare);
    // The wire round trip keeps the hash.
    let wire = serde_json::to_vec(&signed).unwrap();
    let back: crate::ingress::LearnRequest = serde_json::from_slice(&wire).unwrap();
    assert_eq!(body_sha256(&back), bare);
    assert_eq!(back.client_auth, signed.client_auth);
}

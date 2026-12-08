//! The membership proof (DMD-128): one event id is a leaf under a signed
//! stored root.
//!
//! [`build`] picks the newest stored root in `roots.jsonl` that still matches
//! the ledger, and writes the sibling hashes from the event's leaf up to that
//! root, with a copy of the stored root line itself. The stored root already
//! carries the provenance key's signature (DMD-38), so the proof adds none of
//! its own: [`check`] walks the path to the root, compares it with the copied
//! line's `root`, and checks that line's signature.
//!
//! The tree is the one `docs/provenance.md` defines (leaf = SHA-256 of the
//! event id, parent = SHA-256(left || right), odd node promoted). Built
//! bottom up with promotion, it has the shape of the RFC 9162 Merkle tree,
//! so the path is RFC 9162's audit path and [`root_from_path`] is RFC 9162
//! section 2.1.3.2 with dreamd's two hash functions. dreamd's hashes have no
//! RFC 9162 `0x00` / `0x01` prefixes; a leaf here is the hash of an event id
//! (30 bytes) and a node the hash of 64 bytes, so one cannot stand for the
//! other without a SHA-256 collision.
//!
//! What a proof shows: the event id was a leaf under that root, and the
//! holder of the signing key stored that root. It does not show the event's
//! content, that the event is still in the live log, or that the key holder
//! was honest. See `docs/provenance.md`, "Proof object".

use dreamd_protocol::EventId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::provenance::{
    is_readable_root, leaves_of, parse_stored_roots, read_or_empty, root_of, sha256_hex, to_hex,
    ProvenanceFiles, StoredRootLine,
};
use crate::signing::from_hex;

/// `schema_version` of a proof file.
pub const PROOF_SCHEMA_VERSION: &str = "provenance-proof/1.0";

/// One proof. Field order is the key order on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    /// [`PROOF_SCHEMA_VERSION`].
    pub schema_version: String,
    /// The event id the proof is for.
    pub event_id: String,
    /// The leaf's 0-based position among the byte-sorted unique leaves.
    pub leaf_index: u64,
    /// How many leaves the tree under `stored_root` has.
    pub tree_size: u64,
    /// Sibling hashes from the leaf toward the root, 64 lowercase hex each.
    /// A level where the running node was promoted adds no entry.
    pub path: Vec<String>,
    /// The `roots.jsonl` line the path leads to, with its signature.
    pub stored_root: StoredRootLine,
}

impl Proof {
    /// The proof file's bytes: one line of compact JSON and a `\n`.
    #[must_use]
    pub fn to_line(&self) -> Vec<u8> {
        let mut out = serde_json::to_vec(self).expect("proof serializes");
        out.push(b'\n');
        out
    }
}

/// A leaf hash: SHA-256 of the event id's UTF-8 bytes.
#[must_use]
pub fn leaf_hash(event_id: &str) -> [u8; 32] {
    Sha256::digest(event_id.as_bytes()).into()
}

/// A parent hash: SHA-256 of the two raw 32-byte children.
#[must_use]
pub fn node_hash(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(left);
    h.update(right);
    h.finalize().into()
}

/// The sibling hashes from leaf `index` up to the root, built level by level
/// the way the root is: pairs left to right, an odd last node promoted with
/// no sibling. Empty for a one-leaf tree. `index` must be in range.
#[must_use]
pub fn audit_path(leaves: &[[u8; 32]], mut index: usize) -> Vec<[u8; 32]> {
    assert!(index < leaves.len(), "leaf index out of range");
    let mut path = Vec::new();
    let mut level = leaves.to_vec();
    while level.len() > 1 {
        let sibling = index ^ 1;
        if sibling < level.len() {
            path.push(level[sibling]);
        }
        level = level
            .chunks(2)
            .map(|pair| match pair {
                [l, r] => node_hash(l, r),
                [odd] => *odd,
                _ => unreachable!("chunks(2) yields one or two nodes"),
            })
            .collect();
        index /= 2;
    }
    path
}

/// The root that `path` leads to from `leaf` at `index` in a tree of `size`
/// leaves: RFC 9162 section 2.1.3.2, with [`node_hash`] for the interior
/// hash. `None` when the path has the wrong length for that position.
#[must_use]
pub fn root_from_path(
    leaf: [u8; 32],
    index: u64,
    size: u64,
    path: &[[u8; 32]],
) -> Option<[u8; 32]> {
    if index >= size {
        return None;
    }
    let (mut fnode, mut snode) = (index, size - 1);
    let mut r = leaf;
    for p in path {
        if snode == 0 {
            return None;
        }
        if fnode & 1 == 1 || fnode == snode {
            r = node_hash(p, &r);
            if fnode & 1 == 0 {
                while fnode & 1 == 0 && fnode != 0 {
                    fnode >>= 1;
                    snode >>= 1;
                }
            }
        } else {
            r = node_hash(&r, p);
        }
        fnode >>= 1;
        snode >>= 1;
    }
    (snode == 0).then_some(r)
}

/// Why [`build`] wrote no proof.
#[derive(Debug, thiserror::Error)]
pub enum ProofError {
    #[error("provenance files: {0}")]
    Io(#[from] std::io::Error),
    /// `roots.jsonl` holds no stored root.
    #[error("no stored root yet; a dream cycle or forget stores one")]
    NoStoredRoot,
    /// Every stored root fails a check against the ledger, or its signature
    /// does not verify. `dreamd doctor --provenance` names the faults.
    #[error("no stored root still matches the ledger; run `dreamd doctor --provenance`")]
    NoValidRoot,
    /// The id has an edge in the ledger, but only after the newest valid
    /// stored root.
    #[error("{0} is in the ledger but not under a stored root yet; the next dream cycle or forget stores one")]
    NotYetCovered(String),
    /// The ledger has no edge from the id.
    #[error("{0} is not in the provenance ledger")]
    NotInLedger(String),
}

/// Write the proof for `event_id` under the newest stored root that still
/// matches the ledger: its covered bytes hash to `ledger_sha256`, their
/// Merkle root is `root`, and its signature, if it has one, verifies. An
/// unsigned root is used; [`check`] reports it. Read-only.
///
/// Leaves only grow as the ledger grows, so an id that is not a leaf under
/// the newest valid root is under no older one either.
pub fn build(files: &ProvenanceFiles, event_id: &str) -> Result<Proof, ProofError> {
    let history = read_or_empty(&files.roots)?;
    let ledger = read_or_empty(&files.ledger)?;
    let (stored, _) = parse_stored_roots(&history);
    if stored.is_empty() {
        return Err(ProofError::NoStoredRoot);
    }
    let valid = stored.iter().rev().find_map(|(_, line)| {
        let end = usize::try_from(line.ledger_bytes).ok()?;
        let prefix = ledger.get(..end)?;
        let signature_ok = line
            .signature
            .as_ref()
            .is_none_or(|sig| sig.verifies(&line.signed_bytes()));
        (signature_ok && sha256_hex(prefix) == line.ledger_sha256 && root_of(prefix) == line.root)
            .then_some((line, prefix))
    });
    let Some((line, prefix)) = valid else {
        return Err(ProofError::NoValidRoot);
    };
    let leaves = leaves_of(prefix);
    let Ok(index) = leaves.binary_search_by(|l| l.as_str().cmp(event_id)) else {
        return Err(if leaves_of(&ledger).iter().any(|l| l == event_id) {
            ProofError::NotYetCovered(event_id.to_owned())
        } else {
            ProofError::NotInLedger(event_id.to_owned())
        });
    };
    let hashes: Vec<[u8; 32]> = leaves.iter().map(|l| leaf_hash(l)).collect();
    Ok(Proof {
        schema_version: PROOF_SCHEMA_VERSION.to_owned(),
        event_id: event_id.to_owned(),
        leaf_index: index as u64,
        tree_size: leaves.len() as u64,
        path: audit_path(&hashes, index)
            .iter()
            .map(|h| to_hex(h))
            .collect(),
        stored_root: line.clone(),
    })
}

/// Why [`check`] rejected a proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofFault {
    /// `schema_version` is not [`PROOF_SCHEMA_VERSION`], or the copied
    /// stored root is not a `provenance-root` line this version reads.
    WrongSchema,
    /// `event_id` is not an event id.
    BadEventId,
    /// A path hash is not 64 lowercase hex, or the path has the wrong length
    /// for `leaf_index` and `tree_size`.
    BadPath,
    /// The path does not lead to the stored root's `root`: the event id, the
    /// path or the root was changed.
    RootMismatch,
    /// The copied stored root has no signature.
    UnsignedRoot,
    /// The copied stored root's signature does not verify over it.
    BadSignature,
}

impl ProofFault {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WrongSchema => "wrong_schema",
            Self::BadEventId => "bad_event_id",
            Self::BadPath => "bad_path",
            Self::RootMismatch => "root_mismatch",
            Self::UnsignedRoot => "unsigned_root",
            Self::BadSignature => "bad_signature",
        }
    }
}

/// Check one proof on its own: the path leads from the event id's leaf to
/// the copied stored root, and that root's signature verifies. Returns the
/// signing key's public key (hex) on success. Which keys to trust, and
/// whether the stored root is one a store kept, are the caller's checks.
pub fn check(proof: &Proof) -> Result<String, ProofFault> {
    if proof.schema_version != PROOF_SCHEMA_VERSION || !is_readable_root(&proof.stored_root) {
        return Err(ProofFault::WrongSchema);
    }
    if EventId::parse(&proof.event_id).is_err() {
        return Err(ProofFault::BadEventId);
    }
    let path: Vec<[u8; 32]> = proof
        .path
        .iter()
        .map(|h| from_hex::<32>(h))
        .collect::<Option<_>>()
        .ok_or(ProofFault::BadPath)?;
    let root = root_from_path(
        leaf_hash(&proof.event_id),
        proof.leaf_index,
        proof.tree_size,
        &path,
    )
    .ok_or(ProofFault::BadPath)?;
    if to_hex(&root) != proof.stored_root.root {
        return Err(ProofFault::RootMismatch);
    }
    let Some(sig) = &proof.stored_root.signature else {
        return Err(ProofFault::UnsignedRoot);
    };
    if !sig.verifies(&proof.stored_root.signed_bytes()) {
        return Err(ProofFault::BadSignature);
    }
    Ok(sig.public_key.clone())
}

/// The root of `leaves` (already unique and sorted), from leaf hashes: the
/// same tree as the ledger root, for tests and vectors.
#[must_use]
pub fn root_of_leaves(leaves: &[[u8; 32]]) -> [u8; 32] {
    if leaves.is_empty() {
        return Sha256::digest([]).into();
    }
    let mut level = leaves.to_vec();
    while level.len() > 1 {
        level = level
            .chunks(2)
            .map(|pair| match pair {
                [l, r] => node_hash(l, r),
                [odd] => *odd,
                _ => unreachable!("chunks(2) yields one or two nodes"),
            })
            .collect();
    }
    level[0]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provenance::{Kind, Ledger, ROOT_SCHEMA_VERSION};
    use crate::signing::ProvenanceKey;

    /// `n` distinct event ids, sorted.
    fn ids(n: usize) -> Vec<String> {
        let mut v: Vec<String> = (0..n)
            .map(|i| format!("evt_01ARZ3NDEKTSV4RRFFQ69G{i:04}"))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn every_path_leads_to_the_root_and_no_other_position_does() {
        for n in 1..=33 {
            let leaves: Vec<[u8; 32]> = ids(n).iter().map(|i| leaf_hash(i)).collect();
            let root = root_of_leaves(&leaves);
            for (i, leaf) in leaves.iter().enumerate() {
                let path = audit_path(&leaves, i);
                assert_eq!(
                    root_from_path(*leaf, i as u64, n as u64, &path),
                    Some(root),
                    "n={n} i={i}"
                );
                for other in 0..n {
                    if other != i {
                        assert_ne!(
                            root_from_path(*leaf, other as u64, n as u64, &path),
                            Some(root),
                            "n={n} i={i} as {other}"
                        );
                    }
                }
                assert_eq!(root_from_path(*leaf, n as u64, n as u64, &path), None);
            }
        }
    }

    /// The tree sizes in `tests/vectors/proof-vectors.json`.
    const VECTOR_SIZES: [usize; 19] = [
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 33,
    ];

    fn vectors() -> String {
        let trees: Vec<serde_json::Value> = VECTOR_SIZES
            .iter()
            .map(|&n| {
                let leaves = ids(n);
                let hashes: Vec<[u8; 32]> = leaves.iter().map(|i| leaf_hash(i)).collect();
                let paths: Vec<Vec<String>> = (0..n)
                    .map(|i| audit_path(&hashes, i).iter().map(|h| to_hex(h)).collect())
                    .collect();
                serde_json::json!({
                    "leaves": leaves,
                    "root": to_hex(&root_of_leaves(&hashes)),
                    "paths": paths,
                })
            })
            .collect();
        let doc = serde_json::json!({
            "about": "dreamd provenance Merkle tree vectors (DMD-128). Leaf = SHA-256(event id), node = SHA-256(left || right). scripts/check-proof-vectors.py recomputes them with the RFC 9162 MTH and PATH definitions.",
            "trees": trees,
        });
        let mut out = serde_json::to_string_pretty(&doc).unwrap();
        out.push('\n');
        out
    }

    /// The committed vectors are what this code computes. The CI job
    /// `proof-vectors` checks the same file with an independent RFC 9162
    /// implementation. `DREAMD_BLESS_VECTORS=1` rewrites the file.
    #[test]
    fn committed_vectors_match() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/vectors/proof-vectors.json");
        let want = vectors();
        if std::env::var_os("DREAMD_BLESS_VECTORS").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &want).unwrap();
        }
        let have = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\r\n", "\n");
        assert!(
            have == want,
            "proof vectors changed; rerun with DREAMD_BLESS_VECTORS=1"
        );
    }

    #[test]
    fn root_matches_the_ledger_root() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path().join("ledger.jsonl"));
        let all = ids(7);
        let edges: Vec<_> = all
            .iter()
            .rev()
            .map(|i| (Kind::IndexDoc, i.clone(), i.clone()))
            .collect();
        ledger.append(&edges).unwrap();
        let bytes = std::fs::read(ledger.path()).unwrap();
        let leaves: Vec<[u8; 32]> = all.iter().map(|i| leaf_hash(i)).collect();
        assert_eq!(root_of(&bytes), to_hex(&root_of_leaves(&leaves)));
    }

    /// A store with a ledger over `n` ids and one signed stored root over it.
    fn store(n: usize, key: Option<&ProvenanceKey>) -> (tempfile::TempDir, ProvenanceFiles) {
        let dir = tempfile::tempdir().unwrap();
        let files = ProvenanceFiles::in_dir(dir.path());
        let ledger = Ledger::open(files.ledger.clone());
        let edges: Vec<_> = ids(n)
            .into_iter()
            .map(|i| (Kind::IndexDoc, i.clone(), i))
            .collect();
        ledger.append(&edges).unwrap();
        let bytes = std::fs::read(&files.ledger).unwrap();
        let mut line = StoredRootLine {
            schema_version: ROOT_SCHEMA_VERSION.into(),
            at: "2026-11-28T16:50:00Z".into(),
            ledger_lines: n as u64,
            ledger_bytes: bytes.len() as u64,
            ledger_sha256: sha256_hex(&bytes),
            root: root_of(&bytes),
            removals_lines: Some(0),
            removals_bytes: Some(0),
            removals_sha256: Some(sha256_hex(b"")),
            labels_lines: Some(0),
            labels_bytes: Some(0),
            labels_sha256: Some(sha256_hex(b"")),
            review_lines: Some(0),
            review_bytes: Some(0),
            review_sha256: Some(sha256_hex(b"")),
            signature: None,
        };
        if let Some(key) = key {
            line.signature = Some(key.sign(&line.signed_bytes()));
        }
        let mut out = serde_json::to_vec(&line).unwrap();
        out.push(b'\n');
        std::fs::write(&files.roots, out).unwrap();
        (dir, files)
    }

    fn key() -> ProvenanceKey {
        ProvenanceKey::from_seed([7u8; 32])
    }

    #[test]
    fn a_built_proof_checks() {
        let key = key();
        let (_dir, files) = store(5, Some(&key));
        for id in ids(5) {
            let proof = build(&files, &id).unwrap();
            assert_eq!(check(&proof), Ok(key.public_key_hex().to_owned()), "{id}");
            let line = proof.to_line();
            let back: Proof = serde_json::from_slice(&line).unwrap();
            assert_eq!(back, proof);
        }
    }

    #[test]
    fn a_tampered_proof_fails() {
        let key = key();
        let (_dir, files) = store(6, Some(&key));
        let all = ids(6);
        let proof = build(&files, &all[2]).unwrap();

        let mut p = proof.clone();
        p.event_id = all[3].clone();
        assert_eq!(check(&p), Err(ProofFault::RootMismatch));

        let mut p = proof.clone();
        p.path[0] = to_hex(&[0u8; 32]);
        assert_eq!(check(&p), Err(ProofFault::RootMismatch));

        let mut p = proof.clone();
        p.path.pop();
        assert_eq!(check(&p), Err(ProofFault::BadPath));

        let mut p = proof.clone();
        p.leaf_index = 3;
        assert_ne!(check(&p), Ok(key.public_key_hex().to_owned()));

        // Root and path rewritten together: the signature no longer covers it.
        let other = ProvenanceKey::from_seed([8u8; 32]);
        let (_d2, files2) = store(7, Some(&other));
        let mut p = build(&files2, &ids(7)[2]).unwrap();
        let mut root = p.stored_root.clone();
        root.at = "2026-11-29T00:00:00Z".into();
        p.stored_root = root;
        assert_eq!(check(&p), Err(ProofFault::BadSignature));

        let mut p = proof.clone();
        p.stored_root.signature = None;
        assert_eq!(check(&p), Err(ProofFault::UnsignedRoot));

        let mut p = proof;
        p.schema_version = "provenance/1.0".into();
        assert_eq!(check(&p), Err(ProofFault::WrongSchema));
    }

    #[test]
    fn build_refuses_without_a_matching_root() {
        let dir = tempfile::tempdir().unwrap();
        let files = ProvenanceFiles::in_dir(dir.path());
        assert!(matches!(
            build(&files, &ids(1)[0]),
            Err(ProofError::NoStoredRoot)
        ));

        let (_dir, files) = store(3, Some(&key()));
        let stranger = "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        assert!(matches!(
            build(&files, stranger),
            Err(ProofError::NotInLedger(_))
        ));

        // An edge after the stored root.
        Ledger::open(files.ledger.clone())
            .append(&[(Kind::IndexDoc, stranger.into(), stranger.into())])
            .unwrap();
        assert!(matches!(
            build(&files, stranger),
            Err(ProofError::NotYetCovered(_))
        ));

        // An edited covered line.
        let bytes = std::fs::read(&files.ledger).unwrap();
        let edited = String::from_utf8(bytes)
            .unwrap()
            .replacen("index_doc", "index_dox", 1);
        std::fs::write(&files.ledger, edited).unwrap();
        assert!(matches!(
            build(&files, &ids(3)[0]),
            Err(ProofError::NoValidRoot)
        ));
    }
}

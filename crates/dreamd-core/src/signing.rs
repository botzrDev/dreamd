//! The provenance signing key and the signature on a record (DMD-38).
//!
//! One Ed25519 key per user, in the daemon home:
//! `~/.agent/provenance_key.json` ([`DaemonHome::provenance_key`]), mode
//! `0600` on Unix. It is created the first time something signs, and never
//! lives under a project's `.agent/`. It is not the bearer token in
//! `auth.json`.
//!
//! A [`Signature`] is the same object everywhere it appears (a stored root in
//! `roots.jsonl`, a forget receipt): `alg`, `public_key`, `sig`. `sig` is over
//! the record's compact JSON with the `signature` key left out and no trailing
//! newline. Every signature carries its public key, so checking one never
//! needs the key file. Which keys to trust is not decided here.
//!
//! What a signature shows: the holder of that key wrote the record. It does
//! not stop the same user, who holds the key, from rewriting a store and
//! signing it again. See `docs/provenance.md`, "Signatures".
//!
//! [`DaemonHome::provenance_key`]: crate::layout::DaemonHome::provenance_key

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::layout::{home_dir, DaemonHome};

/// `schema_version` of the key file.
pub const KEY_SCHEMA_VERSION: &str = "provenance-key/1.0";

/// The one signature algorithm.
pub const ALG_ED25519: &str = "ed25519";

/// The signature object on a signed record. Field order is the key order on
/// the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signature {
    /// [`ALG_ED25519`].
    pub alg: String,
    /// The Ed25519 public key, 64 lowercase hex.
    pub public_key: String,
    /// The 64-byte signature, 128 lowercase hex.
    pub sig: String,
}

impl Signature {
    /// Does `sig` verify over `message` with `public_key`? Strict Ed25519
    /// verification (no malleable or small-order forms). `false` for any
    /// malformed field or another `alg`.
    #[must_use]
    pub fn verifies(&self, message: &[u8]) -> bool {
        if self.alg != ALG_ED25519 {
            return false;
        }
        let (Some(pk), Some(sig)) = (from_hex::<32>(&self.public_key), from_hex::<64>(&self.sig))
        else {
            return false;
        };
        let Ok(key) = VerifyingKey::from_bytes(&pk) else {
            return false;
        };
        key.verify_strict(message, &ed25519_dalek::Signature::from_bytes(&sig))
            .is_ok()
    }

    /// [`key_id`] of this signature's public key.
    #[must_use]
    pub fn key_id(&self) -> String {
        key_id(&self.public_key)
    }
}

/// A short, stable name for a public key: the first 16 hex of the SHA-256 of
/// its 32 raw bytes. Hex that is not a key is hashed as text, so a bad key
/// still gets a name.
#[must_use]
pub fn key_id(public_key_hex: &str) -> String {
    let digest = match from_hex::<32>(public_key_hex) {
        Some(raw) => Sha256::digest(raw),
        None => Sha256::digest(public_key_hex.as_bytes()),
    };
    to_hex(&digest)[..16].to_owned()
}

/// Errors loading or creating the key file.
#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    /// No home directory, so there is no daemon home to hold the key.
    #[error("no home directory for the provenance key")]
    NoHome,
    #[error("provenance key {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    /// The file exists but is not a `provenance-key/1.0` Ed25519 key whose
    /// public key matches its seed. It is never overwritten.
    #[error("provenance key {path}: not a valid provenance-key/1.0 file")]
    Invalid { path: PathBuf },
}

/// The key file's wire shape. Field order is the key order on the wire.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    schema_version: String,
    alg: String,
    seed: String,
    public_key: String,
}

/// The user's provenance signing key.
pub struct ProvenanceKey {
    key: SigningKey,
    public_hex: String,
}

impl std::fmt::Debug for ProvenanceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the seed.
        f.debug_struct("ProvenanceKey")
            .field("public_key", &self.public_hex)
            .finish_non_exhaustive()
    }
}

impl ProvenanceKey {
    pub(crate) fn from_seed(seed: [u8; 32]) -> Self {
        let key = SigningKey::from_bytes(&seed);
        let public_hex = to_hex(key.verifying_key().as_bytes());
        Self { key, public_hex }
    }

    /// The key at the default place, `~/.agent/provenance_key.json`, created
    /// if missing.
    pub fn load_or_create_default() -> Result<Self, KeyError> {
        let path = default_key_path().ok_or(KeyError::NoHome)?;
        Self::load_or_create(&path)
    }

    /// The key at `path`, created if missing. The directory that holds it,
    /// the daemon home `~/.agent/`, must already exist (`dreamd init`
    /// creates it): creating a key never creates `~/.agent/` as a side
    /// effect. A new key is written to a
    /// temporary file in the same directory, synced, and then hard-linked
    /// into place, so a reader never sees half a key and two processes that
    /// race both end up with the one that landed first. An existing file
    /// that is not a valid key is an error and is left as it is.
    pub fn load_or_create(path: &Path) -> Result<Self, KeyError> {
        match Self::load(path) {
            Ok(key) => return Ok(key),
            Err(KeyError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let io_err = |source| KeyError::Io {
            path: path.to_path_buf(),
            source,
        };
        let mut seed = [0u8; 32];
        getrandom::getrandom(&mut seed).map_err(|e| io_err(io::Error::other(e.to_string())))?;
        let key = Self::from_seed(seed);
        let body = KeyFile {
            schema_version: KEY_SCHEMA_VERSION.to_owned(),
            alg: ALG_ED25519.to_owned(),
            seed: to_hex(&seed),
            public_key: key.public_hex.clone(),
        };
        let mut text = serde_json::to_vec(&body).expect("key file serializes");
        text.push(b'\n');

        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let tmp = dir.join(format!(
            ".provenance_key.{}.{}.tmp",
            std::process::id(),
            to_hex(&seed[..4])
        ));
        let written = write_private(&tmp, &text).and_then(|()| fs::hard_link(&tmp, path));
        let _ = fs::remove_file(&tmp);
        match written {
            Ok(()) => Ok(key),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Self::load(path),
            Err(e) => Err(io_err(e)),
        }
    }

    /// The key at `path`. Missing is an `Io` error of kind `NotFound`.
    pub fn load(path: &Path) -> Result<Self, KeyError> {
        let bytes = fs::read(path).map_err(|source| KeyError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let invalid = || KeyError::Invalid {
            path: path.to_path_buf(),
        };
        let file: KeyFile = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if file.schema_version != KEY_SCHEMA_VERSION || file.alg != ALG_ED25519 {
            return Err(invalid());
        }
        let seed = from_hex::<32>(&file.seed).ok_or_else(invalid)?;
        let key = Self::from_seed(seed);
        if key.public_hex != file.public_key {
            return Err(invalid());
        }
        Ok(key)
    }

    /// The public key, 64 lowercase hex.
    #[must_use]
    pub fn public_key_hex(&self) -> &str {
        &self.public_hex
    }

    /// Sign `message`.
    #[must_use]
    pub fn sign(&self, message: &[u8]) -> Signature {
        Signature {
            alg: ALG_ED25519.to_owned(),
            public_key: self.public_hex.clone(),
            sig: to_hex(&self.key.sign(message).to_bytes()),
        }
    }
}

/// The key that holds a record's signature, written last.
const SIGNATURE_KEY: &[u8] = b",\"signature\":";

/// Append `"signature"` as the last key of `unsigned`, a compact JSON object
/// with no trailing newline, signed over `unsigned` itself. Returns the
/// signed object, again with no trailing newline.
#[must_use]
pub fn sign_object(key: &ProvenanceKey, unsigned: &[u8]) -> Vec<u8> {
    debug_assert_eq!(unsigned.last(), Some(&b'}'));
    let sig = serde_json::to_vec(&key.sign(unsigned)).expect("signature serializes");
    let mut out = Vec::with_capacity(unsigned.len() + SIGNATURE_KEY.len() + sig.len());
    out.extend_from_slice(&unsigned[..unsigned.len() - 1]);
    out.extend_from_slice(SIGNATURE_KEY);
    out.extend_from_slice(&sig);
    out.push(b'}');
    out
}

/// What [`check_object`] found on one signed record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    /// The record has no `signature` key.
    Unsigned,
    /// The signature verifies; the key id signed it.
    Valid { key_id: String },
    /// The record carries a signature that does not verify over it: the
    /// record was edited after it was signed.
    Invalid { key_id: String },
}

/// Check the signature on one record written by [`sign_object`] (a forget
/// receipt line, for example). A trailing newline is ignored. The signature
/// must be the object's last key; the bytes it covers are the object with
/// that key removed. A JSON string cannot hold an unescaped `"`, so the last
/// `,"signature":` in the bytes is the top-level key.
#[must_use]
pub fn check_object(record: &[u8]) -> Check {
    let record = record.strip_suffix(b"\n").unwrap_or(record);
    let Some(at) = record
        .windows(SIGNATURE_KEY.len())
        .rposition(|w| w == SIGNATURE_KEY)
    else {
        return Check::Unsigned;
    };
    let Some(body) = record[at + SIGNATURE_KEY.len()..].strip_suffix(b"}") else {
        return Check::Invalid {
            key_id: String::new(),
        };
    };
    let Ok(sig) = serde_json::from_slice::<Signature>(body) else {
        return Check::Invalid {
            key_id: String::new(),
        };
    };
    let mut unsigned = record[..at].to_vec();
    unsigned.push(b'}');
    let key_id = sig.key_id();
    if sig.verifies(&unsigned) {
        Check::Valid { key_id }
    } else {
        Check::Invalid { key_id }
    }
}

/// `~/.agent/provenance_key.json`, or `None` with no home directory.
#[must_use]
pub fn default_key_path() -> Option<PathBuf> {
    home_dir().map(|home| DaemonHome::new(home.join(".agent")).provenance_key())
}

/// Create `path` (it must not exist) readable by its owner only, write
/// `bytes`, and sync.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Decode exactly `N` bytes of lowercase hex.
pub(crate) fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let bytes = text.as_bytes();
    if bytes.len() != N * 2 {
        return None;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; N];
    for (i, pair) in bytes.chunks_exact(2).enumerate() {
        out[i] = nibble(pair[0])? << 4 | nibble(pair[1])?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn create_then_load_gives_the_same_key() {
        let dir = tmp();
        let path = dir.path().join("home/.agent/provenance_key.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let a = ProvenanceKey::load_or_create(&path).unwrap();
        let b = ProvenanceKey::load_or_create(&path).unwrap();
        assert_eq!(a.public_key_hex(), b.public_key_hex());
        assert_eq!(a.public_key_hex().len(), 64);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(
            "{\"schema_version\":\"provenance-key/1.0\",\"alg\":\"ed25519\",\"seed\":\""
        ));
        assert!(text.ends_with("\"}\n"));
        // No temporary file is left beside it.
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn key_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp();
        let path = dir.path().join("provenance_key.json");
        ProvenanceKey::load_or_create(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_missing_daemon_home_is_not_created() {
        let dir = tmp();
        let path = dir.path().join("home/.agent/provenance_key.json");
        assert!(matches!(
            ProvenanceKey::load_or_create(&path),
            Err(KeyError::Io { .. })
        ));
        assert!(!dir.path().join("home").exists());
    }

    #[test]
    fn a_bad_key_file_is_an_error_and_is_left_alone() {
        let dir = tmp();
        let path = dir.path().join("provenance_key.json");
        fs::write(&path, b"not a key\n").unwrap();
        assert!(matches!(
            ProvenanceKey::load_or_create(&path),
            Err(KeyError::Invalid { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), b"not a key\n");
    }

    #[test]
    fn a_public_key_that_does_not_match_the_seed_is_invalid() {
        let dir = tmp();
        let path = dir.path().join("provenance_key.json");
        let key = ProvenanceKey::load_or_create(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let other = ProvenanceKey::from_seed([7; 32]);
        fs::write(
            &path,
            text.replace(key.public_key_hex(), other.public_key_hex()),
        )
        .unwrap();
        assert!(matches!(
            ProvenanceKey::load(&path),
            Err(KeyError::Invalid { .. })
        ));
    }

    #[test]
    fn signature_verifies_and_a_changed_byte_fails() {
        let key = ProvenanceKey::from_seed([1; 32]);
        let sig = key.sign(b"{\"a\":1}");
        assert_eq!(sig.alg, "ed25519");
        assert_eq!(sig.sig.len(), 128);
        assert!(sig.verifies(b"{\"a\":1}"));
        assert!(!sig.verifies(b"{\"a\":2}"));

        let mut wrong_key = sig.clone();
        wrong_key.public_key = ProvenanceKey::from_seed([2; 32]).public_hex;
        assert!(!wrong_key.verifies(b"{\"a\":1}"));

        let mut bad_hex = sig.clone();
        bad_hex.sig.replace_range(0..2, "zz");
        assert!(!bad_hex.verifies(b"{\"a\":1}"));

        let mut other_alg = sig;
        other_alg.alg = "ecdsa".into();
        assert!(!other_alg.verifies(b"{\"a\":1}"));
    }

    #[test]
    fn key_id_is_sixteen_hex_of_the_raw_key_hash() {
        let key = ProvenanceKey::from_seed([3; 32]);
        let id = key_id(key.public_key_hex());
        assert_eq!(id.len(), 16);
        assert_eq!(
            id,
            to_hex(&Sha256::digest(
                from_hex::<32>(key.public_key_hex()).unwrap()
            ))[..16]
        );
        assert_eq!(key.sign(b"x").key_id(), id);
    }

    #[test]
    fn a_signed_object_checks_and_an_edit_fails() {
        let key = ProvenanceKey::from_seed([4; 32]);
        let signed = sign_object(&key, b"{\"a\":\"x,\\\"signature\\\":\",\"b\":[1]}");
        let text = String::from_utf8(signed.clone()).unwrap();
        assert!(text.starts_with("{\"a\":"));
        assert!(text.contains(",\"b\":[1],\"signature\":{\"alg\":\"ed25519\""));
        let mut line = signed.clone();
        line.push(b'\n');
        let id = key_id(key.public_key_hex());
        assert_eq!(check_object(&line), Check::Valid { key_id: id.clone() });

        let edited = text.replace("[1]", "[2]");
        assert_eq!(
            check_object(edited.as_bytes()),
            Check::Invalid { key_id: id }
        );
        assert_eq!(check_object(b"{\"a\":1}"), Check::Unsigned);
        assert!(matches!(
            check_object(b"{\"a\":1,\"signature\":{\"alg\":1}}"),
            Check::Invalid { .. }
        ));
    }

    #[test]
    fn hex_round_trips_and_rejects_upper_case() {
        let raw = [0xabu8, 0x01, 0xff, 0x10];
        assert_eq!(from_hex::<4>(&to_hex(&raw)), Some(raw));
        assert_eq!(from_hex::<4>("AB01FF10"), None);
        assert_eq!(from_hex::<4>("ab01ff1"), None);
    }
}

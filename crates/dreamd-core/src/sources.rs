//! Source pointers and recall tiers (DMD-11, SPEC v0.3 draft).
//!
//! An event may carry an `x_source` pointer to the bytes it was written
//! from ([`SourcePointer`]). Recall resolves it and reports a [`Tier`] on
//! each hit. The tier is computed here, at recall, from the store and the
//! project's git repository as they are now, and is never stored: no field
//! a caller sends can set it.
//!
//! - A lesson (`lsn_` id) is INFERRED, whatever its sources are.
//! - An event whose code pointer resolves is CITED: the repository has the
//!   commit (or, when the commit object is gone, `HEAD`'s commit), that
//!   commit has the path, and the SHA-256 of the cited lines matches. A blob
//!   pointer resolves when `.agent/captures/blobs/` holds the blob, its
//!   bytes hash to its name, and it has the cited lines.
//! - A captured observation (`obs_` id, DMD-101) is VERBATIM when its blob
//!   is present and hashes to its name, and REPORTED when it is not.
//! - Any other event is REPORTED: no pointer, a pointer that does not
//!   resolve, or an id the store no longer holds.
//!
//! CITED proves the cited lines exist unchanged. It does not check the
//! note's claim against them: a note that says "8080" and cites a line
//! saying 8081 is CITED.
//!
//! [`SourceIndex::load`] reads the log and the decay archive once and keeps
//! only the events that have a pointer; [`cached`] keeps the last index per
//! project until one of those files changes size or modification time. The
//! git repository is opened once per recall ([`SourceIndex::resolve`]), and
//! a pointer is resolved once per recall however many hits share it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use dreamd_protocol::{parse_source_lines, SourcePointer};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::layout::AgentRoot;

/// What a recall hit's source evidence is, strongest first (SPEC v0.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Tier {
    /// Captured bytes, unchanged since capture (`dreamd capture`, DMD-101).
    Verbatim,
    /// The cited span exists and is unchanged. The claim is not checked.
    Cited,
    /// Nothing was checked.
    Reported,
    /// Composed from other memories by the dream cycle.
    Inferred,
}

impl Tier {
    /// The wire token: `VERBATIM`, `CITED`, `REPORTED` or `INFERRED`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verbatim => "VERBATIM",
            Self::Cited => "CITED",
            Self::Reported => "REPORTED",
            Self::Inferred => "INFERRED",
        }
    }
}

/// One hit's tier and the pointer it was computed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub tier: Tier,
    pub pointer: Option<SourcePointer>,
    /// For an observation hit whose record says its bytes are only part of
    /// the output (DMD-262). `None` for every other hit.
    pub truncated: Option<crate::captures::Truncated>,
}

/// Every event in the log or the decay archive that carries a pointer.
#[derive(Debug, Default)]
pub struct SourceIndex {
    pointers: HashMap<String, SourcePointer>,
    /// Each captured observation's blob, and its truncation mark, by `obs_`
    /// id (DMD-101, DMD-262).
    observations: HashMap<String, (String, Option<crate::captures::Truncated>)>,
    project_root: PathBuf,
    blobs_dir: PathBuf,
}

impl SourceIndex {
    /// Read the log and the decay archive. A live line wins over an archived
    /// copy of the same id. Lines that do not parse are skipped, as every
    /// reader does.
    pub fn load(root: &AgentRoot) -> std::io::Result<Self> {
        let mut pointers = HashMap::new();
        for path in archive_files(root)? {
            add_pointers(&mut pointers, &std::fs::read(&path)?);
        }
        match std::fs::read(root.episodic_jsonl()) {
            Ok(bytes) => add_pointers(&mut pointers, &bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let observations = crate::captures::read_observations(root)?
            .into_iter()
            .map(|o| (o.id, (o.sha256, o.truncated)))
            .collect();
        Ok(Self {
            pointers,
            observations,
            project_root: root.project_root().to_path_buf(),
            blobs_dir: blobs_dir(root),
        })
    }

    /// The pointer stored for `id`, if any.
    pub fn pointer(&self, id: &str) -> Option<&SourcePointer> {
        self.pointers.get(id)
    }

    /// The tier of each id, in order. Opens the project's git repository at
    /// most once, and only when some id has a code pointer.
    pub fn resolve<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> Vec<Resolved> {
        self.resolve_hits(ids.into_iter().map(|id| (id, None)))
    }

    /// [`Self::resolve`] for hits that may be observation chunks (DMD-101):
    /// each id comes with the lines its chunk spans. An observation hit is
    /// VERBATIM when its blob is present, hashes to its name and has those
    /// lines, and REPORTED otherwise; its pointer is the blob and the lines.
    pub fn resolve_hits<'a>(
        &self,
        hits: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    ) -> Vec<Resolved> {
        let mut resolver = Resolver::new(&self.project_root, &self.blobs_dir);
        hits.into_iter()
            .map(|(id, lines)| {
                if id.starts_with("obs_") {
                    let Some((sha, truncated)) = self.observations.get(id) else {
                        return Resolved {
                            tier: Tier::Reported,
                            pointer: None,
                            truncated: None,
                        };
                    };
                    let pointer = SourcePointer::Blob {
                        sha256: sha.clone(),
                        lines: lines.map(str::to_string),
                    };
                    return Resolved {
                        tier: if resolver.resolves(&pointer) {
                            Tier::Verbatim
                        } else {
                            Tier::Reported
                        },
                        pointer: Some(pointer),
                        truncated: truncated.clone(),
                    };
                }
                if id.starts_with("lsn_") {
                    return Resolved {
                        tier: Tier::Inferred,
                        pointer: None,
                        truncated: None,
                    };
                }
                match self.pointers.get(id) {
                    None => Resolved {
                        tier: Tier::Reported,
                        pointer: None,
                        truncated: None,
                    },
                    Some(p) => Resolved {
                        tier: if resolver.resolves(p) {
                            Tier::Cited
                        } else {
                            Tier::Reported
                        },
                        pointer: Some(p.clone()),
                        truncated: None,
                    },
                }
            })
            .collect()
    }
}

fn add_pointers(into: &mut HashMap<String, SourcePointer>, bytes: &[u8]) {
    for line in crate::episodic::raw_lines(bytes) {
        if let Some(learning) = line.parsed {
            match learning.x_source {
                Some(p) => {
                    into.insert(learning.id.to_string(), *p);
                }
                // A later line without a pointer wins too (the live log is
                // read last).
                None => {
                    into.remove(learning.id.as_str());
                }
            }
        }
    }
}

fn archive_files(root: &AgentRoot) -> std::io::Result<Vec<PathBuf>> {
    match std::fs::read_dir(root.snapshots_dir()) {
        Ok(entries) => {
            let mut paths: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl") && p.is_file())
                .collect();
            paths.sort();
            Ok(paths)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// `.agent/captures/blobs/`, the local blob store (SPEC v0.3).
pub fn blobs_dir(root: &AgentRoot) -> PathBuf {
    root.agent_dir().join("captures").join("blobs")
}

/// Lowercase hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Lines `start..=end` of `bytes`, each with its own terminator as stored.
/// `None` when the file has fewer lines.
pub fn span(bytes: &[u8], (start, end): (usize, usize)) -> Option<&[u8]> {
    if start == 0 || start > end {
        return None;
    }
    // Byte offset where each line begins, up to the line after `end`.
    let mut line = 1;
    let mut line_start = 0;
    let mut begin = None;
    loop {
        if line_start >= bytes.len() {
            return None; // fewer than `end` lines
        }
        if line == start {
            begin = Some(line_start);
        }
        let next = bytes[line_start..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes.len(), |i| line_start + i + 1);
        if line == end {
            return Some(&bytes[begin?..next]);
        }
        line += 1;
        line_start = next;
    }
}

/// Resolves pointers for one recall: one repository open, one answer per
/// distinct pointer.
struct Resolver<'a> {
    project_root: &'a Path,
    blobs_dir: &'a Path,
    repo: Option<Option<git2::Repository>>,
    memo: HashMap<SourcePointer, bool>,
}

impl<'a> Resolver<'a> {
    fn new(project_root: &'a Path, blobs_dir: &'a Path) -> Self {
        Self {
            project_root,
            blobs_dir,
            repo: None,
            memo: HashMap::new(),
        }
    }

    fn resolves(&mut self, p: &SourcePointer) -> bool {
        if let Some(hit) = self.memo.get(p) {
            return *hit;
        }
        let ok = p.validate().is_ok()
            && match p {
                SourcePointer::Code {
                    commit,
                    path,
                    lines,
                    sha256,
                } => self.code(commit, path, lines, sha256),
                SourcePointer::Blob { sha256, lines } => {
                    blob_resolves(self.blobs_dir, sha256, lines.as_deref())
                }
            };
        self.memo.insert(p.clone(), ok);
        ok
    }

    fn code(&mut self, commit: &str, path: &str, lines: &str, sha256: &str) -> bool {
        let project_root = self.project_root;
        let repo = self
            .repo
            .get_or_insert_with(|| git2::Repository::discover(project_root).ok());
        let Some(repo) = repo.as_ref() else {
            return false;
        };
        let Some(range) = parse_source_lines(lines) else {
            return false;
        };
        // The named commit; only when its object is not in the repository,
        // HEAD's commit (a squash-merged branch that was deleted).
        let found = git2::Oid::from_str(commit)
            .ok()
            .and_then(|oid| repo.find_commit(oid).ok());
        let commit = match found {
            Some(c) => c,
            None => match repo.head().and_then(|h| h.peel_to_commit()) {
                Ok(c) => c,
                Err(_) => return false,
            },
        };
        let Ok(tree) = commit.tree() else {
            return false;
        };
        let Ok(entry) = tree.get_path(Path::new(path)) else {
            return false;
        };
        let Ok(blob) = entry.to_object(repo).and_then(|o| o.peel_to_blob()) else {
            return false;
        };
        span(blob.content(), range).is_some_and(|s| sha256_hex(s) == sha256)
    }
}

fn blob_resolves(blobs_dir: &Path, sha256: &str, lines: Option<&str>) -> bool {
    let path = blobs_dir
        .join("sha256")
        .join(&sha256[..2])
        .join(&sha256[2..]);
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    if sha256_hex(&bytes) != sha256 {
        return false;
    }
    match lines {
        None => true,
        Some(l) => parse_source_lines(l).is_some_and(|r| span(&bytes, r).is_some()),
    }
}

type Stamp = Option<(u64, Option<SystemTime>)>;

fn stamp(path: &Path) -> Stamp {
    std::fs::metadata(path)
        .ok()
        .map(|m| (m.len(), m.modified().ok()))
}

fn stamps(root: &AgentRoot) -> Vec<(PathBuf, Stamp)> {
    let obs = crate::captures::observations_jsonl(root);
    let mut out = vec![
        (root.episodic_jsonl(), stamp(&root.episodic_jsonl())),
        (obs.clone(), stamp(&obs)),
    ];
    for path in archive_files(root).unwrap_or_default() {
        let s = stamp(&path);
        out.push((path, s));
    }
    out
}

type Cache = Mutex<HashMap<PathBuf, (Vec<(PathBuf, Stamp)>, Arc<SourceIndex>)>>;

fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The project's [`SourceIndex`], from memory while neither the log nor any
/// decay archive file changed size or modification time. Never writes.
pub fn cached(root: &AgentRoot) -> std::io::Result<Arc<SourceIndex>> {
    let key = root.project_root().to_path_buf();
    let before = stamps(root);
    if let Some((seen, index)) = cache().lock().expect("source cache poisoned").get(&key) {
        if *seen == before {
            return Ok(Arc::clone(index));
        }
    }
    let index = Arc::new(SourceIndex::load(root)?);
    if stamps(root) == before {
        cache()
            .lock()
            .expect("source cache poisoned")
            .insert(key, (before, Arc::clone(&index)));
    }
    Ok(index)
}

#[cfg(test)]
/// A git repository at `root` with one commit holding `src/server.rs`.
/// Returns the commit id and the SHA-256 of the file's lines 4-5.
pub(crate) fn commit_server_rs(root: &std::path::Path) -> (String, String) {
    const SERVER_RS: &str = "use std::net::SocketAddr;\n\npub fn addr() -> SocketAddr {\n    // The dev server port.\n    SocketAddr::from(([127, 0, 0, 1], 8081))\n}\n";
    let repo = git2::Repository::init(root).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/server.rs"), SERVER_RS).unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_path(std::path::Path::new("src/server.rs"))
        .unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("t", "t@example.invalid").unwrap();
    let oid = repo
        .commit(Some("HEAD"), &sig, &sig, "server", &tree, &[])
        .unwrap();
    let span = span(SERVER_RS.as_bytes(), (4, 5)).unwrap();
    (oid.to_string(), sha256_hex(span))
}

#[cfg(test)]
#[path = "sources_tests.rs"]
mod tests;

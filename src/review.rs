//! Reviewed-file marks, persisted under `.git/scry/reviewed/`.
//!
//! [`ReviewStore`] keys each mark by comparison scope + file content hash and
//! by head path (rename-stable). Because the key includes the content hash, a
//! file that changes after being reviewed is detected as
//! "changed since review" rather than silently keeping its mark.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

use crate::{
    git::run_git_text,
    model::{DiffFileDescriptor, DiffFileView, ResolvedComparison},
};

const REVIEW_DIRECTORY: &str = "scry/reviewed";
const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

struct StableHasher {
    state: u64,
}

impl StableHasher {
    fn new() -> Self {
        Self {
            state: FNV_OFFSET_BASIS,
        }
    }

    fn write_str(&mut self, value: &str) {
        self.write_bytes(value.as_bytes());
        self.write_bytes(&[0]);
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.state ^= u64::from(*byte);
            self.state = self.state.wrapping_mul(FNV_PRIME);
        }
    }

    fn finish_hex(&self) -> String {
        format!("{:016x}", self.state)
    }
}

/// The git directory scry persists into and probes for `index.lock`. In a
/// linked worktree this is the *per-worktree* dir (`<main>/.git/worktrees/<name>`),
/// which holds `HEAD`, the index, and scry's own state — so review/note state is
/// naturally isolated per worktree.
pub(crate) fn get_git_dir(repo_root: &Path) -> Result<PathBuf> {
    resolve_git_path(repo_root, "--git-dir")
}

/// The shared ("common") git directory. Equals [`get_git_dir`] in a normal repo;
/// in a linked worktree it is the main repository's `.git`, where branch refs,
/// `packed-refs`, and reflogs live (a worktree's per-worktree dir only holds
/// `HEAD`, the index, and scry state). The watcher must observe both to catch
/// every ref move.
pub(crate) fn get_git_common_dir(repo_root: &Path) -> Result<PathBuf> {
    resolve_git_path(repo_root, "--git-common-dir")
}

fn resolve_git_path(repo_root: &Path, flag: &str) -> Result<PathBuf> {
    let raw = run_git_text(["rev-parse", flag], repo_root)?;
    let parsed = PathBuf::from(raw.trim());
    let absolute = if parsed.is_absolute() {
        parsed
    } else {
        repo_root.join(parsed)
    };
    // Canonicalize so `starts_with` checks line up with the resolved paths the
    // filesystem watcher reports (e.g. macOS reports `/private/tmp/...`). Fall
    // back to the uncanonicalized path if the dir can't be resolved.
    Ok(fs::canonicalize(&absolute).unwrap_or(absolute))
}

pub(crate) fn comparison_scope_key(comparison: &ResolvedComparison) -> String {
    let mut hasher = StableHasher::new();
    hasher.write_str(&comparison.strategy_id.to_string());
    hasher.write_str(&comparison.base_ref);
    hasher.write_str(&comparison.head_ref);
    hasher.write_str(if comparison.includes_uncommitted {
        "uncommitted"
    } else {
        "committed"
    });
    // Fold the pathspec in so a path-limited view caches independently from the
    // full diff (reviewed/note state must not bleed across different scopes).
    for spec in &comparison.pathspec {
        hasher.write_str(spec);
    }
    hasher.finish_hex()
}

/// Each line is `hash` (legacy) or `hash\tpath`. Path-tagged entries enable
/// changed-since-review detection.
fn parse_reviewed_entries(raw: &str) -> (HashSet<String>, HashMap<String, String>) {
    let mut hashes = HashSet::new();
    let mut key_by_path = HashMap::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match line.split_once('\t') {
            Some((hash, path)) => {
                hashes.insert(hash.to_string());
                key_by_path.insert(path.to_string(), hash.to_string());
            }
            None => {
                hashes.insert(line.to_string());
            }
        }
    }
    (hashes, key_by_path)
}

fn persist_reviewed_entries(
    path: &Path,
    reviewed_hashes: &HashSet<String>,
    key_by_path: &HashMap<String, String>,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }

    let path_by_hash: HashMap<&str, &str> = key_by_path
        .iter()
        .map(|(file_path, hash)| (hash.as_str(), file_path.as_str()))
        .collect();
    let mut entries: Vec<String> = reviewed_hashes
        .iter()
        .map(|hash| match path_by_hash.get(hash.as_str()) {
            Some(file_path) => format!("{hash}\t{file_path}"),
            None => hash.clone(),
        })
        .collect();
    entries.sort_unstable();

    let mut output = entries.join("\n");
    if !output.is_empty() {
        output.push('\n');
    }

    fs::write(path, output)
        .with_context(|| format!("failed to write review state {}", path.display()))
}

pub(crate) fn compute_review_key(
    descriptor: &DiffFileDescriptor,
    left_lines: &[String],
    right_lines: &[String],
) -> String {
    let mut hasher = StableHasher::new();

    hasher.write_str(&descriptor.raw_status);
    hasher.write_str(&descriptor.display_path);
    hasher.write_str(descriptor.base_path.as_deref().unwrap_or(""));
    hasher.write_str(descriptor.head_path.as_deref().unwrap_or(""));

    for line in left_lines {
        hasher.write_str("L");
        hasher.write_str(line);
    }

    for line in right_lines {
        hasher.write_str("R");
        hasher.write_str(line);
    }

    hasher.finish_hex()
}

pub(crate) struct ReviewStore {
    path: PathBuf,
    reviewed_hashes: HashSet<String>,
    /// Last reviewed key per display path — a path present here whose current
    /// key is not in `reviewed_hashes` has changed since it was reviewed.
    key_by_path: HashMap<String, String>,
}

impl ReviewStore {
    pub(crate) fn load(repo_root: &Path, comparison: &ResolvedComparison) -> Result<Self> {
        let git_dir = get_git_dir(repo_root)?;
        let scope_key = comparison_scope_key(comparison);
        let path = git_dir
            .join(REVIEW_DIRECTORY)
            .join(format!("{scope_key}.txt"));

        let (reviewed_hashes, key_by_path) = match fs::read_to_string(&path) {
            Ok(raw) => parse_reviewed_entries(&raw),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                (HashSet::new(), HashMap::new())
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to read review state {}", path.display()));
            }
        };

        Ok(Self {
            path,
            reviewed_hashes,
            key_by_path,
        })
    }

    pub(crate) fn reviewed_flags_for_files(&self, files: &[DiffFileView]) -> Vec<bool> {
        files
            .iter()
            .map(|file| self.reviewed_hashes.contains(&file.review_key))
            .collect()
    }

    /// Files whose path was reviewed before but whose content has changed
    /// since (current key no longer matches the recorded one).
    pub(crate) fn changed_since_review_flags(&self, files: &[DiffFileView]) -> Vec<bool> {
        files
            .iter()
            .map(|file| {
                !self.reviewed_hashes.contains(&file.review_key)
                    && self.key_by_path.contains_key(&file.descriptor.display_path)
            })
            .collect()
    }

    pub(crate) fn set_reviewed(&mut self, review_key: &str, display_path: &str, reviewed: bool) {
        if reviewed {
            // Drop the stale hash this path was previously reviewed under so
            // entries do not accumulate as content evolves.
            if let Some(previous_key) = self.key_by_path.get(display_path)
                && previous_key != review_key
            {
                self.reviewed_hashes.remove(previous_key.as_str());
            }
            self.reviewed_hashes.insert(review_key.to_string());
            self.key_by_path
                .insert(display_path.to_string(), review_key.to_string());
        } else {
            self.reviewed_hashes.remove(review_key);
            self.key_by_path.remove(display_path);
        }
    }

    pub(crate) fn persist(&self) -> Result<()> {
        persist_reviewed_entries(&self.path, &self.reviewed_hashes, &self.key_by_path)
    }
}

#[cfg(test)]
mod tests {
    use super::{compute_review_key, parse_reviewed_entries, persist_reviewed_entries};
    use crate::model::{DiffFileDescriptor, FileContentSource};
    use std::collections::HashMap;
    use std::{
        collections::HashSet,
        fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn unique_temp_file_path() -> PathBuf {
        let now_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("scry-review-test-{now_nanos}.txt"))
    }

    #[test]
    fn parse_handles_legacy_and_path_tagged_lines() {
        let (hashes, by_path) = parse_reviewed_entries("abc\n\n  \ndef\tsrc/a.rs\n");
        assert!(hashes.contains("abc"));
        assert!(hashes.contains("def"));
        assert_eq!(hashes.len(), 2);
        assert_eq!(by_path.get("src/a.rs"), Some(&"def".to_string()));
        assert_eq!(by_path.len(), 1);
    }

    #[test]
    fn persist_round_trip_writes_sorted_lines() {
        let path = unique_temp_file_path();
        let mut hashes = HashSet::new();
        hashes.insert("bbb".to_string());
        hashes.insert("aaa".to_string());

        let mut by_path = HashMap::new();
        by_path.insert("src/b.rs".to_string(), "bbb".to_string());
        persist_reviewed_entries(&path, &hashes, &by_path).expect("persist should succeed");
        let raw = fs::read_to_string(&path).expect("saved file should be readable");
        assert_eq!(raw, "aaa\nbbb\tsrc/b.rs\n");

        let _ = fs::remove_file(path);
    }

    #[test]
    fn changed_since_review_detected_via_path_record() {
        use crate::model::DiffFileView;
        use std::collections::HashSet as Set;

        let descriptor = DiffFileDescriptor {
            raw_status: "M".to_string(),
            display_path: "src/main.rs".to_string(),
            base_path: Some("src/main.rs".to_string()),
            head_path: Some("src/main.rs".to_string()),
            base_source: FileContentSource::Commit,
            head_source: FileContentSource::Commit,
        };
        let make_view = |key: &str| DiffFileView {
            descriptor: descriptor.clone(),
            review_key: key.to_string(),
            left_lines: Vec::new(),
            right_lines: Vec::new(),
            left_language: None,
            right_language: None,
            left_deleted_line_indexes: Set::new(),
            right_added_line_indexes: Set::new(),
            left_max_content_length: 0,
            right_max_content_length: 0,
            unified_rows: Vec::new(),
            aligned_rows: Vec::new(),
            left_line_emphasis: HashMap::new(),
            right_line_emphasis: HashMap::new(),
        };

        let mut store = super::ReviewStore {
            path: unique_temp_file_path(),
            reviewed_hashes: std::collections::HashSet::new(),
            key_by_path: HashMap::new(),
        };

        store.set_reviewed("key-v1", "src/main.rs", true);
        let reviewed_file = make_view("key-v1");
        let changed_file = make_view("key-v2");

        assert_eq!(
            store.reviewed_flags_for_files(std::slice::from_ref(&reviewed_file)),
            vec![true]
        );
        assert_eq!(
            store.changed_since_review_flags(std::slice::from_ref(&reviewed_file)),
            vec![false]
        );
        // Same path, new content hash: not reviewed, but changed-since.
        assert_eq!(
            store.reviewed_flags_for_files(std::slice::from_ref(&changed_file)),
            vec![false]
        );
        assert_eq!(
            store.changed_since_review_flags(std::slice::from_ref(&changed_file)),
            vec![true]
        );

        // Re-reviewing the new content replaces the stale hash.
        store.set_reviewed("key-v2", "src/main.rs", true);
        assert!(!store.reviewed_hashes.contains("key-v1"));
        assert_eq!(
            store.changed_since_review_flags(std::slice::from_ref(&changed_file)),
            vec![false]
        );
    }

    #[test]
    fn review_key_changes_when_file_content_changes() {
        let descriptor = DiffFileDescriptor {
            raw_status: "M".to_string(),
            display_path: "src/main.rs".to_string(),
            base_path: Some("src/main.rs".to_string()),
            head_path: Some("src/main.rs".to_string()),
            base_source: FileContentSource::Commit,
            head_source: FileContentSource::Commit,
        };

        let first = compute_review_key(&descriptor, &["a".to_string()], &["b".to_string()]);
        let second = compute_review_key(&descriptor, &["a".to_string()], &["c".to_string()]);

        assert_ne!(first, second);
    }
}

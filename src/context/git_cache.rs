//! Git metadata remembered per directory by a long-running process (the MCP server), so a call
//! does not run `git` again while nothing `git rev-parse` reads has changed.
//!
//! Each entry keeps a fingerprint of what Git consults: the `.git` entry of every directory
//! from the working directory up to the repository's top level (up to `/` outside a
//! repository), and inside the repository `HEAD`, the branch ref it names, `packed-refs` and
//! `reftable/tables.list` (inode, size and modification time; Git replaces these files on every
//! change). Every lookup re-reads the fingerprint with a few `stat` calls. A difference, a layout
//! this module does not model, a `GIT_DIR`-style environment variable, a `.git` that Git did not
//! report as a repository, or an entry older than [`MAX_AGE`] runs `git` again.
//! `.taskvoice.toml` is not cached: [`super::resolve_context`] reads it on every call.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use super::GitMetadata;
use crate::state::{Links, read_regular};

/// The longest an entry is trusted, for what the fingerprint cannot see (Git configuration such
/// as `safe.directory`, or a repository moved and replaced in place).
pub(crate) const MAX_AGE: Duration = Duration::from_secs(60);
/// The most of a Git file (`HEAD`, a `.git` file, `commondir`) that is read: each holds one line.
const MAX_GIT_FILE_BYTES: u64 = 64 * 1024;
/// Directories remembered at once; the cache starts over when it is full.
const MAX_ENTRIES: usize = 64;
/// Environment variables that change how Git finds the repository; with any of them set, every
/// lookup runs `git`.
const DISCOVERY_VARIABLES: [&str; 5] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
];

/// Git metadata per directory, checked for changes on every lookup.
#[derive(Debug)]
pub(crate) struct GitCache {
    entries: Mutex<HashMap<PathBuf, Entry>>,
    max_age: Duration,
}

impl Default for GitCache {
    fn default() -> Self {
        Self::with_max_age(MAX_AGE)
    }
}

#[derive(Debug)]
struct Entry {
    meta: Option<GitMetadata>,
    fingerprint: Fingerprint,
    stored_at: Instant,
}

/// What Git reads to answer `rev-parse` for one directory.
#[derive(Debug, PartialEq, Eq)]
struct Fingerprint {
    stamps: Vec<Option<Stamp>>,
    head: Option<String>,
}

/// One file system entry, enough to tell a replaced or rewritten file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    is_dir: bool,
    inode: u64,
    /// Size and modification time; left out for directories, whose times change with every
    /// entry Git creates inside them.
    len: u64,
    modified: Option<SystemTime>,
}

impl GitCache {
    pub(crate) fn with_max_age(max_age: Duration) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            max_age,
        }
    }

    /// The Git metadata of `dir`: remembered when still current, otherwise from `detect` (in
    /// production [`super::detect_git_metadata`]).
    pub(crate) fn metadata(
        &self,
        dir: &Path,
        detect: impl Fn(&Path) -> Option<GitMetadata>,
    ) -> Option<GitMetadata> {
        if discovery_overridden(|name| std::env::var_os(name)) {
            return detect(dir);
        }
        {
            let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = entries.get(dir)
                && entry.stored_at.elapsed() < self.max_age
                && fingerprint(dir, entry.meta.as_ref()).as_ref() == Some(&entry.fingerprint)
            {
                return entry.meta.clone();
            }
        }
        // `git` runs outside the lock.
        let meta = detect(dir);
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        match fingerprint(dir, meta.as_ref()) {
            Some(fingerprint) => {
                if entries.len() >= MAX_ENTRIES {
                    entries.clear();
                }
                entries.insert(
                    dir.to_path_buf(),
                    Entry {
                        meta: meta.clone(),
                        fingerprint,
                        stored_at: Instant::now(),
                    },
                );
            }
            None => {
                entries.remove(dir);
            }
        }
        meta
    }
}

/// Whether the environment tells Git where the repository is, so discovery cannot be modelled.
fn discovery_overridden(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    DISCOVERY_VARIABLES
        .iter()
        .any(|name| var(name).is_some_and(|value| !value.is_empty()))
}

/// The fingerprint of `dir` given what Git reported for it, or `None` when this module cannot
/// tell when the answer changes (then the answer is not remembered).
fn fingerprint(dir: &Path, meta: Option<&GitMetadata>) -> Option<Fingerprint> {
    let dir = fs::canonicalize(dir).ok()?;
    let top = match meta {
        Some(meta) => {
            let top = fs::canonicalize(&meta.toplevel).ok()?;
            if !dir.starts_with(&top) {
                return None;
            }
            Some(top)
        }
        None => None,
    };
    let mut stamps = Vec::new();
    for ancestor in dir.ancestors() {
        let git = stamp(&ancestor.join(".git"));
        // Outside a repository a `.git` anywhere above means Git declined it (ownership, a
        // ceiling, a timeout): ask again next time.
        if top.is_none() && git.is_some() {
            return None;
        }
        stamps.push(git);
        if top.as_deref() == Some(ancestor) {
            break;
        }
    }
    let mut head = None;
    if let Some(top) = &top {
        let git_dir = git_dir(top)?;
        let head_path = git_dir.join("HEAD");
        let content = read_git_file(&head_path)?;
        stamps.push(stamp(&head_path));
        let common = common_dir(&git_dir)?;
        if let Some(name) = content.trim().strip_prefix("ref:") {
            stamps.push(stamp(&common.join(safe_ref(name.trim())?)));
        }
        stamps.push(stamp(&common.join("packed-refs")));
        stamps.push(stamp(&common.join("reftable").join("tables.list")));
        head = Some(content);
    }
    Some(Fingerprint { stamps, head })
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = fs::metadata(path).ok()?;
    let is_dir = meta.is_dir();
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = 0;
    Some(Stamp {
        is_dir,
        inode,
        len: if is_dir { 0 } else { meta.len() },
        modified: if is_dir { None } else { meta.modified().ok() },
    })
}

/// The repository's Git directory: `<top>/.git`, or the one a `.git` file (worktree,
/// submodule) points to.
fn git_dir(top: &Path) -> Option<PathBuf> {
    let dot_git = top.join(".git");
    let meta = fs::metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git);
    }
    let content = read_git_file(&dot_git)?;
    let target = content.trim().strip_prefix("gitdir:")?.trim();
    let path = Path::new(target);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        top.join(path)
    })
}

/// Where a worktree's shared refs live (`commondir`), or the Git directory itself.
fn common_dir(git_dir: &Path) -> Option<PathBuf> {
    let path = git_dir.join("commondir");
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(git_dir.to_path_buf()),
        _ => {
            let content = read_git_file(&path)?;
            let path = Path::new(content.trim());
            Some(if path.is_absolute() {
                path.to_path_buf()
            } else {
                git_dir.join(path)
            })
        }
    }
}

/// A small Git file as text, read only if it is a regular file (a repository may hold a link to
/// a device or a pipe where Git keeps one); `None` otherwise, so Git runs again.
fn read_git_file(path: &Path) -> Option<String> {
    let bytes = read_regular(path, Links::Follow, MAX_GIT_FILE_BYTES).ok()?;
    String::from_utf8(bytes).ok()
}

/// A ref name from `HEAD` as a relative path, or `None` for anything unexpected.
fn safe_ref(name: &str) -> Option<&Path> {
    let path = Path::new(name);
    (name.starts_with("refs/") && path.components().all(|c| matches!(c, Component::Normal(_))))
        .then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::detect_git_metadata;
    use crate::test_git::{init, init_with_commit, run};
    use std::cell::Cell;
    use tempfile::TempDir;

    /// Looks up `dir` and returns the metadata and whether `git` ran.
    fn lookup(cache: &GitCache, dir: &Path) -> (Option<GitMetadata>, bool) {
        let ran = Cell::new(false);
        let meta = cache.metadata(dir, |d| {
            ran.set(true);
            detect_git_metadata(d)
        });
        (meta, ran.get())
    }

    /// Whether `git` ran for a directory outside any repository (`None` if one was found).
    fn ran_outside_repo(cache: &GitCache, dir: &Path) -> Option<bool> {
        let (meta, ran) = lookup(cache, dir);
        meta.is_none().then_some(ran)
    }

    fn branch_sha(meta: &Option<GitMetadata>) -> String {
        meta.as_ref().unwrap().git_ref.resolve().unwrap()
    }

    #[test]
    fn remembers_metadata_until_the_branch_or_commit_changes() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("paper");
        fs::create_dir_all(repo.join("src")).unwrap();
        init_with_commit(&repo, "README.md", "x\n");
        let dir = repo.join("src");
        let cache = GitCache::default();

        let (first, ran) = lookup(&cache, &dir);
        assert!(ran);
        assert!(branch_sha(&first).starts_with("main@"), "{first:?}");
        let (again, ran) = lookup(&cache, &dir);
        assert!(!ran, "unchanged repository: no git");
        assert_eq!(branch_sha(&again), branch_sha(&first));

        run(&repo, &["checkout", "-q", "-b", "ablation"]);
        let (switched, ran) = lookup(&cache, &dir);
        assert!(ran);
        assert!(branch_sha(&switched).starts_with("ablation@"));

        run(&repo, &["commit", "-q", "--allow-empty", "-m", "next"]);
        let (committed, ran) = lookup(&cache, &dir);
        assert!(ran);
        assert_ne!(branch_sha(&committed), branch_sha(&switched));
        assert!(!lookup(&cache, &dir).1);

        // Packing moves the ref without changing it: git runs again and agrees.
        run(&repo, &["pack-refs", "--all"]);
        let (packed, ran) = lookup(&cache, &dir);
        assert!(ran);
        assert_eq!(branch_sha(&packed), branch_sha(&committed));
        run(
            &repo,
            &["commit", "-q", "--allow-empty", "-m", "after packing"],
        );
        let (after_pack, ran) = lookup(&cache, &dir);
        assert!(ran);
        assert_ne!(branch_sha(&after_pack), branch_sha(&packed));

        run(&repo, &["checkout", "-q", "--detach"]);
        let (detached, ran) = lookup(&cache, &dir);
        assert!(ran);
        assert!(!branch_sha(&detached).contains('@'), "{detached:?}");
    }

    #[test]
    fn notices_repositories_created_nested_or_removed() {
        let tmp = TempDir::new().unwrap();
        let outer = tmp.path().join("outer");
        let inner = outer.join("inner");
        fs::create_dir_all(&inner).unwrap();
        let cache = GitCache::default();

        // Outside any repository: remembered until a repository appears above.
        assert_eq!(ran_outside_repo(&cache, &inner), Some(true));
        assert_eq!(ran_outside_repo(&cache, &inner), Some(false));
        init(&outer);
        let (meta, ran) = lookup(&cache, &inner);
        assert!(ran);
        let top =
            |m: &Option<GitMetadata>| fs::canonicalize(&m.as_ref().unwrap().toplevel).unwrap();
        assert_eq!(top(&meta), fs::canonicalize(&outer).unwrap());
        assert_eq!(
            meta.as_ref().unwrap().git_ref.resolve(),
            None,
            "unborn branch"
        );

        // The first commit of an unborn branch.
        run(&outer, &["commit", "-q", "--allow-empty", "-m", "first"]);
        let (born, ran) = lookup(&cache, &inner);
        assert!(ran);
        assert!(branch_sha(&born).starts_with("main@"));

        // A repository created between the directory and the top level takes over.
        init(&inner);
        let (nested, ran) = lookup(&cache, &inner);
        assert!(ran);
        assert_eq!(top(&nested), fs::canonicalize(&inner).unwrap());
        assert!(!lookup(&cache, &inner).1);

        fs::remove_dir_all(inner.join(".git")).unwrap();
        let (back, ran) = lookup(&cache, &inner);
        assert!(ran);
        assert_eq!(top(&back), fs::canonicalize(&outer).unwrap());

        fs::remove_dir_all(&outer).unwrap();
        assert_eq!(ran_outside_repo(&cache, &inner), Some(true));
        assert_eq!(
            ran_outside_repo(&cache, &inner),
            Some(true),
            "a missing directory is never kept"
        );
    }

    #[test]
    fn worktrees_follow_their_own_head_and_old_entries_expire() {
        let tmp = TempDir::new().unwrap();
        let main = tmp.path().join("paper");
        fs::create_dir_all(&main).unwrap();
        init_with_commit(&main, "README.md", "x\n");
        let worktree = tmp.path().join("paper-figures");
        run(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "figures",
                worktree.to_str().unwrap(),
            ],
        );
        let cache = GitCache::default();
        let (meta, _) = lookup(&cache, &worktree);
        assert!(branch_sha(&meta).starts_with("figures@"));
        assert_eq!(
            meta.as_ref().unwrap().common_repo_name.as_deref(),
            Some("paper")
        );
        assert!(!lookup(&cache, &worktree).1);

        // Work on the main checkout leaves the worktree's answer alone.
        run(
            &main,
            &["commit", "-q", "--allow-empty", "-m", "main moves"],
        );
        assert!(!lookup(&cache, &worktree).1);

        run(
            &worktree,
            &["commit", "-q", "--allow-empty", "-m", "figure"],
        );
        let (moved, ran) = lookup(&cache, &worktree);
        assert!(ran);
        assert_ne!(branch_sha(&moved), branch_sha(&meta));
        run(&worktree, &["checkout", "-q", "-b", "figures-2"]);
        let (switched, ran) = lookup(&cache, &worktree);
        assert!(ran);
        assert!(branch_sha(&switched).starts_with("figures-2@"));

        let expiring = GitCache::with_max_age(Duration::ZERO);
        assert!(lookup(&expiring, &worktree).1);
        assert!(lookup(&expiring, &worktree).1);
    }

    #[test]
    fn git_location_variables_and_odd_refs_bypass_the_cache() {
        assert!(!discovery_overridden(|_| None));
        assert!(!discovery_overridden(|_| Some("".into())));
        assert!(discovery_overridden(|name| {
            (name == "GIT_DIR").then(|| "/elsewhere/.git".into())
        }));
        assert!(safe_ref("refs/heads/main").is_some());
        for odd in ["refs/../config", "/etc/passwd", "HEAD"] {
            assert!(safe_ref(odd).is_none(), "{odd}");
        }
    }
}

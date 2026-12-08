//! The state of a repository with a worktree, as git and the filesystem show it.

use std::collections::BTreeMap;
use std::path::Path;

use gitperoxide::gix;

use crate::git;

/// What a checkout scenario compares between implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// `git ls-files -s`.
    pub index: String,
    /// Every directory, file and symbolic link below the worktree root, `.git` excluded.
    pub worktree: Vec<Item>,
    /// What `HEAD` points to: the ref name if it is symbolic, and the object id if it resolves.
    pub head: String,
    /// All refs.
    pub refs: String,
    /// `git status --porcelain=v2 --untracked-files=all`, without refreshing the index.
    pub status: String,
}

impl Snapshot {
    /// Take a snapshot of the repository whose worktree is `dir`.
    ///
    /// No command writes to the repository, so the index file is unchanged.
    pub fn take(dir: &Path) -> Snapshot {
        let head = format!(
            "{} {}",
            git::output(dir, &["symbolic-ref", "-q", "HEAD"])
                .stdout
                .escape_ascii(),
            git::rev_parse(dir, "HEAD").unwrap_or_default()
        );
        Snapshot {
            index: git::run(dir, &["ls-files", "-s"]),
            worktree: worktree(dir),
            head,
            refs: git::refs(dir),
            status: git::run(
                dir,
                &[
                    "--no-optional-locks",
                    "status",
                    "--porcelain=v2",
                    "--untracked-files=all",
                ],
            ),
        }
    }
}

/// An entry of the worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// The path relative to the worktree root, with `/` as separator.
    pub path: String,
    /// What it is.
    pub kind: ItemKind,
}

/// The kind of an [`Item`] and what is compared of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemKind {
    /// A directory.
    Directory,
    /// A regular file with its permission bits (zero where there are none) and its content.
    File {
        /// The permission bits.
        mode: u32,
        /// The content.
        content: Vec<u8>,
    },
    /// A symbolic link to the target.
    Symlink(String),
    /// Something else.
    Other,
}

/// Every directory, file and symbolic link below `root`, except the top-level `.git`, sorted by
/// path.
pub fn worktree(root: &Path) -> Vec<Item> {
    let mut items = Vec::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("readable directory") {
            let path = entry.expect("readable directory entry").path();
            if dir == root && path.file_name() == Some(".git".as_ref()) {
                continue;
            }
            let metadata = std::fs::symlink_metadata(&path).expect("readable metadata");
            let kind = if metadata.is_dir() {
                dirs.push(path.clone());
                ItemKind::Directory
            } else if metadata.is_symlink() {
                let target = std::fs::read_link(&path).expect("readable link");
                ItemKind::Symlink(target.to_string_lossy().into_owned())
            } else if metadata.is_file() {
                ItemKind::File {
                    mode: permission_bits(&metadata),
                    content: std::fs::read(&path).unwrap_or_default(),
                }
            } else {
                ItemKind::Other
            };
            items.push(Item {
                path: relative(root, &path),
                kind,
            });
        }
    }
    items.sort_by(|a, b| a.path.cmp(&b.path));
    items
}

#[cfg(unix)]
fn permission_bits(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn permission_bits(_metadata: &std::fs::Metadata) -> u32 {
    0
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .expect("below the root")
        .to_string_lossy()
        .replace('\\', "/")
}

/// The identity of a file: its inode, device and modification time, in nanoseconds.
pub type FileIdentity = (u64, u64, i128);

/// The [`FileIdentity`] of every regular file below `root`, `.git` excluded, by path.
pub fn file_identities(root: &Path) -> BTreeMap<String, FileIdentity> {
    worktree(root)
        .into_iter()
        .filter(|item| matches!(item.kind, ItemKind::File { .. }))
        .map(|item| {
            let metadata =
                std::fs::symlink_metadata(root.join(&item.path)).expect("readable metadata");
            (item.path, identity(&metadata))
        })
        .collect()
}

#[cfg(unix)]
fn identity(metadata: &std::fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt;
    (
        metadata.ino(),
        metadata.dev(),
        i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec()),
    )
}

#[cfg(not(unix))]
fn identity(metadata: &std::fs::Metadata) -> FileIdentity {
    let mtime = metadata
        .modified()
        .expect("modification time")
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after the epoch");
    (0, 0, mtime.as_nanos() as i128)
}

/// The paths of index entries whose recorded file metadata (modification and status change
/// times, size, inode and device) differs from what `lstat` reports for the file, each with
/// both values. The index is read with gix, so that nothing refreshes it first.
pub fn stat_mismatches(dir: &Path) -> Vec<String> {
    let repo = gix::open_opts(dir, gix::open::Options::isolated()).expect("open repository");
    let index = repo.open_index().expect("readable index");
    let mut mismatches = Vec::new();
    for entry in index.entries() {
        let path = entry.path(&index).to_string();
        let file = dir.join(&path);
        let actual = gix::index::fs::Metadata::from_path_no_follow(&file)
            .ok()
            .and_then(|metadata| gix::index::entry::Stat::from_fs(&metadata).ok());
        let recorded = &entry.stat;
        let same = actual.is_some_and(|actual| {
            actual.mtime == recorded.mtime
                && actual.ctime == recorded.ctime
                && actual.size == recorded.size
                && actual.ino == recorded.ino
                && actual.dev == recorded.dev
        });
        if !same {
            mismatches.push(format!("{path}: index {recorded:?}, file {actual:?}"));
        }
    }
    mismatches
}

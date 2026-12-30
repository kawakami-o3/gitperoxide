//! The state of a repository with a worktree, as git and the filesystem show it.

use std::collections::BTreeMap;
use std::path::Path;

use gitperoxide::gix;

use crate::git;

/// What a checkout scenario compares between implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// `git ls-files -s -v`: the entries with their stage, each after the tag that `-v` gives
    /// (lowercase for those that are assume-unchanged, `S` for skip-worktree, `M` for unmerged).
    pub index: String,
    /// The paths of the index entries added with intent-to-add.
    pub intent_to_add: Vec<String>,
    /// Every directory, file and symbolic link below the worktree root, `.git` excluded, and the
    /// `.git` of nested repositories without their content.
    pub worktree: Vec<Item>,
    /// What `HEAD` points to: the ref name if it is symbolic, and the object id if it resolves.
    pub head: String,
    /// All refs.
    pub refs: String,
    /// `git status --porcelain=v2 --untracked-files=all`, without refreshing the index: its exit
    /// status, standard output and standard error, as git fails on some states (a symbolic link
    /// at a submodule's path).
    pub status: String,
}

impl Snapshot {
    /// Take a snapshot of the repository whose worktree is `dir`.
    ///
    /// Every git command runs with `--no-optional-locks`, and none writes to the repository, so
    /// the index file is unchanged.
    pub fn take(dir: &Path) -> Snapshot {
        let run = |args: &[&str]| {
            let args: Vec<&str> = std::iter::once("--no-optional-locks")
                .chain(args.iter().copied())
                .collect();
            git::run(dir, &args)
        };
        // `HEAD` is listed with the refs where it resolves, in place of `git rev-parse HEAD` and
        // `git symbolic-ref HEAD`.
        let listed = run(&[
            "for-each-ref",
            "--include-root-refs",
            "--format=%(objectname) %(refname) %(symref)",
        ]);
        let mut resolved = None;
        let mut refs = Vec::new();
        for line in listed.lines() {
            let mut fields = line.splitn(3, ' ');
            let (id, name) = (fields.next().unwrap_or(""), fields.next().unwrap_or(""));
            if name == "HEAD" {
                resolved = Some(format!("{} {id}", fields.next().unwrap_or("")));
            } else if name.starts_with("refs/") {
                refs.push(format!("{id} {name}"));
            }
        }
        let head = resolved.unwrap_or_else(|| {
            let args = ["--no-optional-locks", "symbolic-ref", "-q", "HEAD"];
            format!(
                "{} ",
                git::output(dir, &args)
                    .stdout
                    .trim_ascii_end()
                    .escape_ascii()
            )
        });
        Snapshot {
            index: run(&["ls-files", "-s", "-v"]),
            intent_to_add: intent_to_add(dir),
            worktree: worktree(dir),
            head,
            refs: refs.join("\n"),
            status: status(dir),
        }
    }
}

/// `git status --porcelain=v2 --untracked-files=all` in `dir`, without refreshing the index or
/// the index of a submodule: the exit status, standard output and standard error.
fn status(dir: &Path) -> String {
    let out = git::output(
        dir,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--untracked-files=all",
        ],
    );
    format!(
        "{}\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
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
    /// The `.git` file or directory of a nested repository, whose content is not compared: it
    /// holds absolute paths and times that differ from one build to the next. [`repositories`]
    /// tells whether it changed.
    Repository {
        /// Whether it is a directory rather than a file.
        directory: bool,
    },
    /// Something else.
    Other,
}

/// Every directory, file and symbolic link below `root`, except the top-level `.git`, sorted by
/// path. The `.git` of a nested repository is one item, without its content.
pub fn worktree(root: &Path) -> Vec<Item> {
    let mut items = Vec::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("readable directory") {
            let path = entry.expect("readable directory entry").path();
            let is_git = path.file_name() == Some(".git".as_ref());
            if dir == root && is_git {
                continue;
            }
            let metadata = std::fs::symlink_metadata(&path).expect("readable metadata");
            let kind = if is_git && (metadata.is_dir() || metadata.is_file()) {
                ItemKind::Repository {
                    directory: metadata.is_dir(),
                }
            } else if metadata.is_dir() {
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

/// The identity of a file: its inode, device and modification time, in nanoseconds. Off Unix
/// the inode and device are 0, so the modification time alone tells files apart.
pub type FileIdentity = (u64, u64, i128);

/// The [`FileIdentity`] of every regular file and symbolic link below `root`, `.git` excluded,
/// by path. Symbolic links are not followed.
pub fn file_identities(root: &Path) -> BTreeMap<String, FileIdentity> {
    worktree(root)
        .into_iter()
        .filter(|item| matches!(item.kind, ItemKind::File { .. } | ItemKind::Symlink(_)))
        .map(|item| {
            let metadata =
                std::fs::symlink_metadata(root.join(&item.path)).expect("readable metadata");
            (item.path, identity(&metadata))
        })
        .collect()
}

/// The type, size, modification time and inode of everything in a nested repository.
pub type RepositoryEntry = (&'static str, u64, i128, u64);

/// Every entry of the `.git` of each nested repository below `root` and of `.git/modules` of
/// the repository at `root`, by path, with its [`RepositoryEntry`]. Symbolic links are not
/// followed. A checkout that leaves submodules alone leaves this unchanged.
pub fn repositories(root: &Path) -> BTreeMap<String, RepositoryEntry> {
    let mut entries = BTreeMap::new();
    let modules = root.join(".git").join("modules");
    if modules.exists() {
        record_tree(root, &modules, &mut entries);
    }
    for item in worktree(root) {
        if let ItemKind::Repository { .. } = item.kind {
            record_tree(root, &root.join(&item.path), &mut entries);
        }
    }
    entries
}

/// Record `path` and, if it is a directory, everything below it, into `entries`.
fn record_tree(root: &Path, path: &Path, entries: &mut BTreeMap<String, RepositoryEntry>) {
    let metadata = std::fs::symlink_metadata(path).expect("readable metadata");
    let kind = if metadata.is_dir() {
        "directory"
    } else if metadata.is_symlink() {
        "symlink"
    } else if metadata.is_file() {
        "file"
    } else {
        "other"
    };
    let (ino, _, mtime) = identity(&metadata);
    entries.insert(relative(root, path), (kind, metadata.len(), mtime, ino));
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path).expect("readable directory") {
            record_tree(root, &entry.expect("readable entry").path(), entries);
        }
    }
}

/// The inode of every directory, file and symbolic link below `root`, by path, not following
/// symbolic links. Off Unix every value is 0.
pub fn inodes(root: &Path) -> BTreeMap<String, u64> {
    worktree(root)
        .into_iter()
        .map(|item| {
            let metadata =
                std::fs::symlink_metadata(root.join(&item.path)).expect("readable metadata");
            (item.path, identity(&metadata).0)
        })
        .collect()
}

/// The inode and the status change time (ctime, in nanoseconds) of `metadata`, which tell a
/// directory made anew from the one that was there even where its inode number is reused. Off
/// Unix both are 0.
#[cfg(unix)]
pub fn inode_and_ctime(metadata: &std::fs::Metadata) -> (u64, i128) {
    use std::os::unix::fs::MetadataExt;
    (
        metadata.ino(),
        i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec()),
    )
}

/// The inode and the status change time of `metadata`. Off Unix both are 0.
#[cfg(not(unix))]
pub fn inode_and_ctime(_metadata: &std::fs::Metadata) -> (u64, i128) {
    (0, 0)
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
/// both values. Submodules are left out. The index is read with gix, so that nothing refreshes
/// it first.
pub fn stat_mismatches(dir: &Path) -> Vec<String> {
    let repo = gix::open_opts(dir, gix::open::Options::isolated()).expect("open repository");
    let index = repo.open_index().expect("readable index");
    let mut mismatches = Vec::new();
    for entry in index.entries() {
        // git records the metadata of a submodule's directory only when it creates it, and
        // neither git nor gix compares it.
        if entry.mode == gix::index::entry::Mode::COMMIT {
            continue;
        }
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

/// The paths of index entries added with intent-to-add, read with gix.
fn intent_to_add(dir: &Path) -> Vec<String> {
    read_index(dir)
        .map(|index| {
            index
                .entries()
                .iter()
                .filter(|entry| {
                    entry
                        .flags
                        .contains(gix::index::entry::Flags::INTENT_TO_ADD)
                })
                .map(|entry| entry.path(&index).to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn read_index(dir: &Path) -> Option<gix::index::File> {
    let repo = gix::open_opts(dir, gix::open::Options::isolated()).expect("open repository");
    repo.index_path()
        .exists()
        .then(|| repo.open_index().expect("readable index"))
}

/// Like [`stat_mismatches`] (which leaves out submodules), leaving out the entries that need not
/// match their file after a checkout that keeps local changes: entries whose file is missing or
/// has other content or another kind (a symbolic link for a file, or a file whose owner's
/// executable bit differs from the entry's mode), and entries added with intent-to-add or marked
/// assume-unchanged. With `core.symlinks=false`, a regular file has the content of a symbolic
/// link's entry when it holds the link's target, as git writes it then. A regular file has the
/// content of its entry when it has the blob's bytes and git stores it as the blob, after the
/// conversions of its attributes.
pub fn stat_mismatches_of_unchanged_files(dir: &Path) -> Vec<String> {
    use gix::index::entry::{Flags, Mode};

    let Some(index) = read_index(dir) else {
        return Vec::new();
    };
    let repo = gix::open_opts(dir, gix::open::Options::isolated()).expect("open repository");
    let symlinks = repo
        .filesystem_options()
        .expect("readable configuration")
        .symlink;
    let mut mismatches = Vec::new();
    for entry in index.entries() {
        if entry
            .flags
            .intersects(Flags::INTENT_TO_ADD | Flags::ASSUME_VALID)
            || entry.mode == Mode::COMMIT
        {
            continue;
        }
        let path = entry.path(&index).to_string();
        let file = dir.join(&path);
        let Ok(metadata) = std::fs::symlink_metadata(&file) else {
            continue;
        };
        let content = if metadata.is_symlink() {
            if entry.mode != Mode::SYMLINK {
                continue;
            }
            match std::fs::read_link(&file) {
                Ok(target) => match gix::path::os_str_into_bstr(target.as_os_str()) {
                    Ok(target) => target.to_vec(),
                    Err(_) => continue,
                },
                Err(_) => continue,
            }
        } else {
            let kind_differs = match entry.mode {
                Mode::FILE => owner_executable(&metadata),
                Mode::FILE_EXECUTABLE => cfg!(unix) && !owner_executable(&metadata),
                Mode::SYMLINK => symlinks,
                _ => false,
            };
            if !metadata.is_file() || kind_differs {
                continue;
            }
            let Ok(content) = std::fs::read(&file) else {
                continue;
            };
            content
        };
        let id = gix::objs::compute_hash(entry.id.kind(), gix::objs::Kind::Blob, &content)
            .expect("hashing works");
        if id != entry.id {
            continue;
        }
        // The content as git stores it, after the conversions of the attributes, may differ from
        // a file that has the bytes of the blob.
        if metadata.is_file() && entry.mode != Mode::SYMLINK {
            let cleaned = git::output(dir, &["hash-object", "--path", &path, "--", &path]);
            if !cleaned.status.success()
                || gix::ObjectId::from_hex(cleaned.stdout.trim_ascii()).ok() != Some(entry.id)
            {
                continue;
            }
        }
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

/// Whether the owner's executable bit of the file is set. Off Unix, files have none.
fn owner_executable(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o100 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

/// The paths of index entries whose recorded size is zero although their blob is not empty: git
/// sets it so ("smudges" the entry) for racily clean entries whose file was changed, so that the
/// change remains visible.
pub fn smudged_entries(dir: &Path) -> Vec<String> {
    let Some(index) = read_index(dir) else {
        return Vec::new();
    };
    index
        .entries()
        .iter()
        .filter(|entry| entry.stat.size == 0 && !entry.id.is_empty_blob())
        .map(|entry| entry.path(&index).to_string())
        .collect()
}

/// What `switch` and `detach` change in the git directory of a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitDir {
    /// The bytes of `HEAD`.
    pub head: Vec<u8>,
    /// The reflogs below `logs` of the worktree's git directory, and of the common directory
    /// (`common/logs/...`) if it is another one, by path: the bytes of files, and directories and
    /// other entries by kind.
    pub reflogs: BTreeMap<String, String>,
    /// The names of the entries in the git directory, such as `MERGE_MSG` or `HEAD.lock`, and of
    /// the entries of its directories other than `objects`, `refs` and `logs`, such as
    /// `rebase-merge/head-name`.
    pub files: Vec<String>,
}

/// The [`GitDir`] of the worktree at `worktree`.
pub fn git_dir(worktree: &Path) -> GitDir {
    let path = |out: &str| {
        let path = Path::new(out);
        if path.is_absolute() {
            path.to_owned()
        } else {
            worktree.join(path)
        }
    };
    let (git_dir, common) = match git::own_git_dir(worktree) {
        Some(dir) => (dir.clone(), dir),
        None => {
            let args = ["rev-parse", "--absolute-git-dir", "--git-common-dir"];
            let dirs = git::run(worktree, &args);
            let mut dirs = dirs.lines();
            (
                path(dirs.next().expect("the git directory")),
                path(dirs.next().expect("the common directory")),
            )
        }
    };
    let mut reflogs = BTreeMap::new();
    let mut roots = vec![("", git_dir.join("logs"))];
    let same = |a: &Path, b: &Path| {
        std::fs::canonicalize(a).ok().is_some()
            && std::fs::canonicalize(a).ok() == std::fs::canonicalize(b).ok()
    };
    if !same(&git_dir, &common) {
        roots.push(("common/", common.join("logs")));
    }
    for (prefix, root) in roots {
        let mut pending = vec![root.clone()];
        while let Some(path) = pending.pop() {
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let name = format!("{prefix}logs/{}", relative(&root, &path));
            if metadata.is_dir() {
                reflogs.insert(name, "<directory>".to_owned());
                for entry in std::fs::read_dir(&path).expect("readable directory") {
                    pending.push(entry.expect("readable entry").path());
                }
            } else if metadata.is_file() {
                let content = std::fs::read(&path).expect("readable reflog");
                reflogs.insert(name, String::from_utf8_lossy(&content).into_owned());
            } else {
                reflogs.insert(name, "<other>".to_owned());
            }
        }
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&git_dir).expect("readable git directory") {
        let entry = entry.expect("readable entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().is_ok_and(|kind| kind.is_dir())
            && !["objects", "refs", "logs", "worktrees", "modules"].contains(&name.as_str())
        {
            for inner in std::fs::read_dir(entry.path()).expect("readable directory") {
                let inner = inner.expect("readable entry");
                files.push(format!("{name}/{}", inner.file_name().to_string_lossy()));
            }
        }
        files.push(name);
    }
    files.sort();
    GitDir {
        head: std::fs::read(git_dir.join("HEAD")).expect("readable HEAD"),
        reflogs,
        files,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Format;

    /// The head of a snapshot is what `git symbolic-ref` and `git rev-parse` tell, and the refs are
    /// ids and names, also where one is symbolic.
    #[test]
    fn heads_and_refs_are_read_as_git_resolves_them() {
        let scratch = tempfile::tempdir().expect("create temporary directory");
        let repo = scratch.path();
        git::init(repo, Format::Sha1, false);
        let check = |what: &str, resolves: bool| {
            let name = git::output(repo, &["symbolic-ref", "-q", "HEAD"]).stdout;
            let id = git::rev_parse(repo, "HEAD");
            assert_eq!(id.is_some(), resolves, "{what}");
            let name = String::from_utf8_lossy(&name);
            let expected = format!("{} {}", name.trim_end(), id.unwrap_or_default());
            let snapshot = Snapshot::take(repo);
            assert_eq!(snapshot.head, expected, "{what}");
            assert_eq!(snapshot.refs, git::refs(repo), "{what}");
        };
        let point = |name: &str, to: &str| git::run(repo, &["symbolic-ref", name, to]);
        check("unborn", false);
        git::commit(repo, "file", "1\n", "message");
        check("a branch", true);
        point("refs/heads/alias", "refs/heads/main");
        point("HEAD", "refs/heads/alias");
        check("a chain", true);
        point("refs/heads/dangling", "refs/heads/none");
        point("HEAD", "refs/heads/dangling");
        check("a chain that ends nowhere", false);
        point("HEAD", "refs/other/main");
        check("another namespace", false);
        point("HEAD", "refs/heads/main");
        git::run(repo, &["checkout", "--quiet", "--detach"]);
        check("detached", true);
    }
}

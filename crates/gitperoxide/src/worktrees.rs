//! The worktrees of a repository and the branches they use.

use std::path::{Path, PathBuf};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::refs::{FullName, FullNameRef, Target};

use crate::ref_update::{BoxError, MAX_REFS_READ};

/// Why the branches that worktrees use could not be found.
#[derive(Debug)]
pub(crate) enum Error {
    Unsupported(String),
    Ref(BoxError),
}

/// What to do with a worktree whose administration files `gitdir` or `HEAD` are missing, as after
/// creating or removing it was interrupted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Incomplete {
    Refuse,
    /// As git does.
    Skip,
}

fn unreadable(path: &Path, err: &std::io::Error) -> Error {
    Error::Unsupported(format!(
        "the worktree administration file {} that cannot be read: {err}",
        path.display()
    ))
}

fn is_missing(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::NotFound
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The worktrees other than the one of `repo`, each with its git directory and its path, also
/// those whose directory is gone or that are locked.
///
/// The main worktree is left out only if the configuration explicitly says the repository is bare
/// (`core.bare`).
pub(crate) fn others(
    repo: &gix::Repository,
    incomplete: Incomplete,
) -> Result<Vec<(PathBuf, PathBuf)>, Error> {
    // gix may give the common directory of a linked worktree as `<its git dir>/../..`.
    let common = &canonical(repo.common_dir());
    let current = canonical(repo.git_dir());
    let mut others: Vec<(PathBuf, PathBuf)> = Vec::new();
    if *common != current && repo.config_snapshot().boolean("core.bare") != Some(true) {
        let worktree = match common.file_name() {
            Some(name) if name == ".git" => common.parent().unwrap_or(common),
            _ => common,
        };
        others.push((common.to_owned(), worktree.to_owned()));
    }
    let linked = common.join("worktrees");
    match std::fs::read_dir(&linked) {
        Ok(entries) => {
            for entry in entries {
                let dir = entry.map_err(|err| unreadable(&linked, &err))?.path();
                // git follows a symbolic link to a directory there.
                let is_dir = match std::fs::metadata(&dir) {
                    Ok(metadata) => metadata.is_dir(),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                    Err(err) => return Err(unreadable(&dir, &err)),
                };
                if !is_dir || canonical(&dir) == current {
                    continue;
                }
                let gitdir = dir.join("gitdir");
                let content = match std::fs::read(&gitdir) {
                    Ok(content) => content,
                    Err(err) if incomplete == Incomplete::Skip && is_missing(&err) => continue,
                    Err(err) => return Err(unreadable(&gitdir, &err)),
                };
                let path = gix::path::from_bstr(content.trim().as_bstr())
                    .map_err(|err| unreadable(&gitdir, &std::io::Error::other(err)))?;
                let path = dir.join(path);
                let worktree = path.parent().unwrap_or(&path).to_owned();
                others.push((dir, worktree));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(unreadable(&linked, &err)),
    }
    Ok(others)
}

/// The branch names that the worktree whose git directory is `git_dir` uses: where its `HEAD`
/// leads, and the content of `rebase-merge/head-name`, `rebase-apply/head-name` and
/// `BISECT_START`, trimmed, as it is and below `refs/heads/`. Also whether one of these files
/// holds hexadecimal digits only.
pub(crate) fn used_names(
    repo: &gix::Repository,
    git_dir: &Path,
    incomplete: Incomplete,
) -> Result<(Vec<BString>, bool), Error> {
    let mut names = Vec::new();
    let head_path = git_dir.join("HEAD");
    let head = match std::fs::symlink_metadata(&head_path) {
        Ok(metadata) if metadata.is_symlink() => None,
        Ok(_) => Some(std::fs::read(&head_path).map_err(|err| unreadable(&head_path, &err))?),
        Err(err) if incomplete == Incomplete::Skip && is_missing(&err) => Some(Vec::new()),
        Err(err) => return Err(unreadable(&head_path, &err)),
    };
    let Some(head) = head else {
        // git reads it as a symbolic ref, to the branch the link points to.
        return Err(Error::Unsupported(format!(
            "the symbolic link {} of a worktree",
            head_path.display()
        )));
    };
    if let Some(name) = head.strip_prefix(b"ref:") {
        // Every name on the way is collected: git compares the last one it reaches, within the
        // refs it reads.
        let mut name = BString::from(name.trim());
        for _ in 1..MAX_REFS_READ {
            if !shared_ref(name.as_ref()) {
                // Resolved in the ref store of that worktree, which this one does not read.
                return Err(Error::Unsupported(format!(
                    "the HEAD of the worktree at {}, which leads to the ref {name} of that \
                     worktree",
                    git_dir.display()
                )));
            }
            names.push(name.clone());
            let Ok(full) = FullName::try_from(name.clone()) else {
                break;
            };
            match find_ref(repo, full.as_ref())? {
                Some(gix::refs::Reference {
                    target: Target::Symbolic(next),
                    ..
                }) => name = next.as_bstr().to_owned(),
                _ => break,
            }
        }
        names.push(name);
    }
    let hex_len = repo.object_hash().len_in_hex();
    let mut hex = false;
    for file in [
        "rebase-merge/head-name",
        "rebase-apply/head-name",
        "BISECT_START",
    ] {
        let path = git_dir.join(file);
        let content = match std::fs::read(&path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(unreadable(&path, &err)),
        };
        let name = content.trim();
        if name.is_empty() {
            continue;
        }
        // git reads an id from the first digits, whatever follows them.
        hex |= name.iter().all(u8::is_ascii_hexdigit)
            || name
                .get(..hex_len)
                .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit));
        let mut below_heads = BString::from("refs/heads/");
        below_heads.extend_from_slice(name);
        names.push(name.into());
        names.push(below_heads);
    }
    Ok((names, hex))
}

/// Whether the ref `name` is shared by all worktrees, so that the ref store of this worktree
/// reads the same as that of another one.
fn shared_ref(name: &BStr) -> bool {
    name.starts_with(b"refs/")
        && !["refs/worktree/", "refs/bisect/", "refs/rewritten/"]
            .iter()
            .any(|prefix| name.starts_with(prefix.as_bytes()))
}

/// The refs that a rebase with `--update-refs` in the worktree whose git directory is `git_dir`
/// moves when it ends. Each takes three lines of the file: the name, and the ids before and after.
pub(crate) fn refs_to_update(git_dir: &Path) -> Result<Vec<BString>, Error> {
    let path = git_dir.join("rebase-merge/update-refs");
    match std::fs::read(&path) {
        Ok(content) => Ok(content.lines().step_by(3).map(Into::into).collect()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(unreadable(&path, &err)),
    }
}

/// Find the ref `name` exactly, loose or packed.
pub(crate) fn find_ref(
    repo: &gix::Repository,
    name: &FullNameRef,
) -> Result<Option<gix::refs::Reference>, Error> {
    let found = repo
        .refs
        .try_find(name)
        .map_err(|err| Error::Ref(err.into()))?;
    // A partial name may be looked up below other prefixes too.
    Ok(found.filter(|reference| reference.name.as_ref() == name))
}

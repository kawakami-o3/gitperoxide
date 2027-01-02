//! The submodules of a worktree, and other repositories in it.

use std::path::{Path, PathBuf};

use gix::bstr::{BStr, BString, ByteSlice};

use crate::gitmodules::{Gitmodules, Source};
use crate::lookup;

type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// The mode and id of the entry at `path` in `tree`.
pub(crate) fn entry_at(
    repo: &gix::Repository,
    tree: gix::ObjectId,
    path: &BStr,
) -> Result<Option<(gix::objs::tree::EntryMode, gix::ObjectId)>, BoxError> {
    let tree = repo.find_tree(tree)?;
    let entry = tree.lookup_entry(path.split(|&byte| byte == b'/').map(BString::from))?;
    Ok(entry.map(|entry| (entry.mode(), entry.object_id())))
}

/// The submodules of the worktree's `.gitmodules`: the file, or if there is none, the one in
/// `index`, or the one of `HEAD`. None while the file has a conflict in the index.
pub(crate) fn worktree_gitmodules(
    repo: &gix::Repository,
    workdir: &Path,
    index: &gix::index::State,
) -> Result<Gitmodules, BoxError> {
    let name = b".gitmodules".as_bstr();
    if index
        .entry_range(name)
        .is_some_and(|range| index.entries()[range].iter().any(|e| e.stage_raw() != 0))
    {
        return Ok(Gitmodules::default());
    }
    let file = workdir.join(".gitmodules");
    // git looks for the file with `lstat()`, and reads nothing from one it cannot read, such as
    // a directory or a symbolic link that leads nowhere.
    if std::fs::symlink_metadata(&file).is_ok() {
        return match std::fs::read(&file) {
            Ok(content) => Gitmodules::read(&content, Source::WorktreeFile).map_err(Into::into),
            Err(_) => Ok(Gitmodules::default()),
        };
    }
    let staged = index
        .entry_by_path_and_stage(name, gix::index::entry::Stage::Unconflicted)
        .map(|entry| entry.id);
    let blob = match staged {
        Some(id) => Some(id),
        None => match repo.head_tree_id_or_empty() {
            Ok(tree) if !tree.is_empty_tree() => entry_at(repo, tree.detach(), name)?
                .filter(|(mode, _)| !mode.is_tree() && !mode.is_commit())
                .map(|(_, id)| id),
            _ => None,
        },
    };
    let Some(id) = blob else {
        return Ok(Gitmodules::default());
    };
    match lookup::try_find(repo, id)? {
        Some(object) if object.kind == gix::object::Kind::Blob => {
            Gitmodules::read(&object.data, Source::WorktreeBlob).map_err(Into::into)
        }
        _ => Ok(Gitmodules::default()),
    }
}

/// The git directory `<dir>/.git` leads to, if it leads to one.
pub(crate) fn git_dir(dir: &Path) -> Option<PathBuf> {
    let dot_git = dir.join(".git");
    let git_dir = if dot_git.is_file() {
        gix::discover::path::from_gitdir_file(&dot_git).ok()?
    } else {
        dot_git
    };
    gix::discover::is_git(&git_dir).ok().map(|_| git_dir)
}

/// Open the submodule whose git directory is `git_dir` as git's `rev-list` in it sees it: with
/// the environment that git does not pass to it left out, and whoever owns it.
pub(crate) fn open(
    superproject: &gix::Repository,
    git_dir: PathBuf,
) -> Result<gix::Repository, BoxError> {
    let mut options = superproject
        .open_options()
        .clone_without_trust()
        .with_enforced_trust(gix::sec::Trust::Full);
    options.permissions.env.objects = gix::sec::Permission::Deny;
    let repo = options.open(git_dir)?;
    let snapshot = repo.config_snapshot();
    crate::connection::check_repository(&repo, snapshot.plumbing())
        .map_err(|err| crate::push::Error::from(err).to_string())?;
    Ok(lookup::current(&repo))
}

/// What the `HEAD` of a repository is, as git's `repo_resolve_gitlink_ref()` reads it: without
/// looking for the commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Head {
    /// The branch has no commit.
    Unborn,
    Commit(gix::ObjectId),
}

/// Read the `HEAD` of the repository whose worktree is `dir`, in the worktree of `superproject`.
pub(crate) fn head(superproject: &gix::Repository, dir: &Path) -> Result<Head, BoxError> {
    let git_dir = git_dir(dir).ok_or("its .git leads to no repository")?;
    let repo = open(superproject, git_dir)?;
    if repo.object_hash() != superproject.object_hash() {
        return Err(format!("its object format is {}", repo.object_hash()).into());
    }
    let head = repo.head()?;
    if head.is_unborn() {
        return Ok(Head::Unborn);
    }
    match head.id() {
        Some(id) if !id.is_null() => Ok(Head::Commit(id.detach())),
        _ => Err("its HEAD leads to no commit".into()),
    }
}

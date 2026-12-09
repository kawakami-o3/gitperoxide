//! Checkout into an existing worktree.
//!
//! [`tree()`] moves the index and the worktree from the tree of `HEAD` to another tree, with
//! the two-way merge of `git read-tree -m -u <HEAD> <tree>` ([`Mode::Safe`]) or the reset of
//! `git read-tree --reset -u <tree>` ([`Mode::Force`]). `HEAD` itself is not changed.
//!
//! # Local changes
//!
//! Local changes are differences of the index from `HEAD`, of the worktree from the index, and
//! files that are not tracked at paths the target tree adds. Each path is decided from its entry
//! in `HEAD`, in the index and in the target tree, and from whether its file is unchanged,
//! modified or missing; modifications that keep the file's size and modification time are found
//! by the content, and a file that was only touched counts as unchanged.
//!
//! - [`Mode::Safe`] follows git's two-way merge. Staged changes and changes in the worktree are
//!   kept where the target tree has the path as `HEAD` has it, or as the index has it. A path
//!   whose index entry matches `HEAD` takes the target's version if its file is unchanged or
//!   missing. Everything else that would lose a change is refused with [`Error::LocalChanges`],
//!   which lists every such path. An index with unmerged entries is refused with
//!   [`Error::Unmerged`].
//! - [`Mode::Force`] follows `git read-tree --reset -u`: the index becomes the target tree, and
//!   files are written or removed accordingly, including files only the index has. Files that
//!   are not tracked, or ignored, at paths of the target tree are replaced, as are files and
//!   symbolic links at their parent directories; a symbolic link is removed itself, never
//!   followed. As with git, an entry marked assume-unchanged whose file was modified is refused
//!   with [`Error::LocalChanges`] if the target tree changes or removes it.
//!
//! Unlike git, Safe refuses ignored files in the way as it refuses files that are not tracked.
//!
//! # What is not supported
//!
//! The following are refused with [`Error::Unsupported`] before anything is changed, in both
//! modes:
//!
//! - a tracked path (of `HEAD` or the index) whose worktree has a directory, a symbolic link or
//!   anything else than a regular file at it, or something other than a directory at one of its
//!   parents
//! - a directory at a path where the target tree adds a file
//! - an intent-to-add entry at a path where `HEAD` or the target tree has an empty file
//! - with `core.ignoreCase`, paths of the target tree whose directory exists in another case, or
//!   that differ only in case from a path that exists, other than a file renamed to a name that
//!   differs only in case; with `core.ignoreCase` or `core.precomposeUnicode`, paths of the
//!   target tree, or of the index after the checkout, that the filesystem would treat as the same
//!   path
//! - modes other than `100644` (executable files, symbolic links, submodules) in `HEAD`, the
//!   index or the target tree, and paths that are a file in one of them and a directory in
//!   another
//! - sparse checkout, entries marked skip-worktree, sparse indexes, and
//!   `extensions.compatObjectFormat`
//! - files whose content would be converted when written: a `filter`, `ident` or
//!   `working-tree-encoding` attribute, or end-of-line conversion
//! - an `info/attributes` file, since gix gives it lower precedence than git does
//! - a `core.sharedRepository` setting other than the default
//! - on Windows without `core.longPaths`, a file to write or remove whose absolute path has 248
//!   UTF-16 units or more, where Git for Windows fails
//!
//! # How the checkout proceeds
//!
//! The index is locked first, and is kept locked until it is written. With the lock held, the
//! index and `HEAD` are read again, and the checks run in this order: the repository's
//! configuration; with Safe, unmerged entries; the entries of `HEAD`, the index and the target
//! tree; the worktree, path by path, where unsupported states come before local changes; the
//! index after the checkout; and, on Windows, the length of the paths to write and remove. Then
//! the files of removed paths are removed, along with directories that become empty, and new and
//! changed files are written. Files that do not change are not touched. Finally the index is
//! written: entries that are kept keep their file metadata and marks (refreshed where the file
//! is unchanged), entries taken from the target tree get the metadata of the written file.
//!
//! The index is written in version 2 (or 3, if an entry needs it) and without extensions, which
//! git recreates when it needs them.
//!
//! A file that cannot be removed does not fail the checkout: it remains in the worktree as an
//! untracked file and is reported in [`Outcome::not_removed`], as git does. A file that cannot be
//! written fails the checkout with [`Error::Write`] once all other files were handled, and the
//! index is not written, as git does.

mod decision;
mod engine;
mod error;

use std::sync::atomic::AtomicBool;

pub use error::{Error, LocalChange, LocalChangeKind, PathError};

/// How to treat local changes. Without local changes, both modes give the same result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// Keep local changes, and refuse the checkout with [`Error::LocalChanges`] if it would lose
    /// them, like `git read-tree -m -u <HEAD> <tree>`.
    Safe,
    /// Discard local changes, like `git read-tree --reset -u <tree>`. Untracked files are kept,
    /// except where they are in the way of the target tree's files.
    Force,
}

/// The result of a checkout.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct Outcome {
    /// The number of files removed from the worktree.
    pub files_removed: usize,
    /// The number of files written to the worktree.
    pub files_written: usize,
    /// The files that could not be removed. They remain in the worktree, and the index no longer
    /// tracks them.
    pub not_removed: Vec<PathError>,
}

/// Prepare checking out `tree_ish` into the worktree of `repo`.
///
/// `tree_ish` may be a tree, or a commit or tag that leads to one.
pub fn tree(repo: &gix::Repository, tree_ish: impl Into<gix::ObjectId>, mode: Mode) -> Prepare<'_> {
    Prepare {
        repo,
        tree_ish: tree_ish.into(),
        mode,
    }
}

/// A checkout that is ready to run with [`Prepare::execute()`].
pub struct Prepare<'repo> {
    repo: &'repo gix::Repository,
    tree_ish: gix::ObjectId,
    mode: Mode,
}

impl Prepare<'_> {
    /// Check out the tree into the index and the worktree.
    ///
    /// `should_interrupt` is checked until the first file is changed; once that happened, the
    /// checkout runs to the end.
    pub fn execute(
        self,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Error> {
        let Prepare {
            repo,
            tree_ish,
            mode,
        } = self;
        let workdir = repo.workdir().ok_or(Error::NoWorktree)?.to_owned();
        let target_tree = peel_to_tree(repo, tree_ish)?;

        let lock = gix::lock::File::acquire_to_update_resource(
            repo.index_path(),
            gix::lock::acquire::Fail::Immediately,
            None,
            // `core.sharedRepository` other than the default is refused before anything is
            // written, so the lock gets the permissions of the default policy.
            Default::default(),
        )
        .map_err(|err| {
            if err.is_retryable() {
                Error::Locked
            } else {
                Error::Lock(err.into())
            }
        })?;

        // With the lock held, read the index and HEAD again: they may have changed since `repo`
        // was opened, and nobody else can change the index until it is written.
        let index = read_index(repo)?;
        let head_tree = head_tree(repo)?;
        let head = repo
            .index_from_tree(&head_tree)
            .map_err(Error::boxed(Error::Objects))?;
        let target = repo.index_from_tree(&target_tree).map_err(|err| {
            if err.is_validation() {
                Error::InvalidPath(err.into())
            } else {
                Error::Objects(err.into())
            }
        })?;

        engine::update(
            engine::Update {
                repo,
                workdir: &workdir,
                lock,
                index,
                rule: match mode {
                    Mode::Safe => engine::Rule::TwoWayMerge { head: head.into() },
                    Mode::Force => engine::Rule::Reset { head: head.into() },
                },
                target: target.into(),
            },
            progress,
            should_interrupt,
        )
    }
}

fn peel_to_tree(repo: &gix::Repository, id: gix::ObjectId) -> Result<gix::ObjectId, Error> {
    let object = match repo.find_object(id) {
        Ok(object) => object,
        Err(err) if err.is_not_found() => return Err(Error::NotATree(id)),
        Err(err) => return Err(Error::Objects(err.into())),
    };
    match object.peel_to_tree() {
        Ok(tree) => Ok(tree.id),
        Err(err) if err.is_not_found() => Err(Error::Objects(err.into())),
        Err(_) => Err(Error::NotATree(id)),
    }
}

/// Read the index from disk, or start from an empty one if there is no index file.
fn read_index(repo: &gix::Repository) -> Result<gix::index::State, Error> {
    match std::fs::symlink_metadata(repo.index_path()) {
        Ok(_) => Ok(repo
            .open_index()
            .map_err(Error::boxed(Error::Index))?
            .into()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Ok(gix::index::State::new(repo.object_hash()))
        }
        Err(err) => Err(Error::Index(err.into())),
    }
}

/// The tree of `HEAD`, or the empty tree if `HEAD` is unborn.
fn head_tree(repo: &gix::Repository) -> Result<gix::ObjectId, Error> {
    let mut head = repo.head().map_err(Error::boxed(Error::Head))?;
    if head.is_unborn() {
        return Ok(gix::ObjectId::empty_tree(repo.object_hash()));
    }
    let commit = head.peel_to_commit().map_err(Error::boxed(Error::Head))?;
    commit
        .tree_id()
        .map(|id| id.detach())
        .map_err(Error::boxed(Error::Head))
}

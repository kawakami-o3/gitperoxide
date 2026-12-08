//! Checkout into an existing worktree.
//!
//! [`tree()`] moves the index and the worktree from the tree of `HEAD` to another tree, with
//! the two-way merge of `git read-tree -m -u <HEAD> <tree>`. `HEAD` itself is not changed.
//!
//! # What is supported
//!
//! The worktree must be clean, and the change must consist of regular files (mode `100644`)
//! being added, modified or removed. Without local changes, [`Mode::Safe`] and [`Mode::Force`]
//! give the same result, as with git.
//!
//! Everything else is refused with [`Error::Unsupported`] before anything is changed, in both
//! modes:
//!
//! - local changes: an index that differs from `HEAD` (including intent-to-add entries and
//!   unmerged entries), and tracked files that were modified or removed in the worktree,
//!   including modifications that keep the size and modification time
//! - entries marked assume-unchanged, since their files are not examined
//! - files that are not tracked, or ignored, at a path the target tree adds, and anything other
//!   than a directory at a parent of such a path
//! - with `core.ignoreCase`, paths of the target tree that differ only in case from a path that
//!   exists, other than a file renamed to a name that differs only in case; with
//!   `core.ignoreCase` or `core.precomposeUnicode`, paths of the target tree that the
//!   filesystem would treat as the same path
//! - modes other than `100644` (executable files, symbolic links, submodules), and paths that
//!   change between a file and a directory
//! - sparse checkout, entries marked skip-worktree, sparse indexes, and
//!   `extensions.compatObjectFormat`
//! - files whose content would be converted when written: a `filter`, `ident` or
//!   `working-tree-encoding` attribute, or end-of-line conversion
//! - an `info/attributes` file, since gix gives it lower precedence than git does
//! - a `core.sharedRepository` setting other than the default
//!
//! # How the checkout proceeds
//!
//! The index is locked first, and is kept locked until it is written. With the lock held, the
//! index and `HEAD` are read again and every condition above is checked. Then files that the
//! target tree no longer has are removed, along with directories that become empty, and new and
//! modified files are written. Files that do not change are not touched. Finally the index is
//! written from the target tree; entries of unchanged files keep their recorded file metadata.
//!
//! The index is written in version 2 (or 3, if an entry needs it) and without extensions, which
//! git recreates when it needs them.
//!
//! A file that cannot be removed does not fail the checkout: it remains in the worktree as an
//! untracked file and is reported in [`Outcome::not_removed`], as git does. A file that cannot be
//! written fails the checkout with [`Error::Write`] once all other files were handled, and the
//! index is not written, as git does.

mod engine;
mod error;

use std::sync::atomic::AtomicBool;

pub use error::{Error, PathError};

/// How to treat local changes.
///
/// Local changes are refused with [`Error::Unsupported`] in both modes, so both modes give the
/// same result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// Keep local changes, and refuse the checkout if it would overwrite them, like
    /// `git read-tree -m -u <HEAD> <tree>`.
    Safe,
    /// Discard local changes, like `git read-tree --reset -u <tree>`.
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
                rule: engine::Rule::TwoWayMerge {
                    head: head.into(),
                    mode,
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

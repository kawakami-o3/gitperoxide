use std::fmt;
use std::path::PathBuf;

use gix::bstr::BString;

use super::Outcome;

type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// A path of the worktree and the error that occurred for it.
#[derive(Debug)]
#[non_exhaustive]
pub struct PathError {
    /// The path relative to the root of the worktree, with `/` as separator.
    pub path: BString,
    /// What went wrong.
    pub error: std::io::Error,
}

/// A local change that a checkout would lose, and why it would be lost.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LocalChange {
    /// The path relative to the root of the worktree, with `/` as separator. For a file or
    /// symbolic link that is in the way of a parent directory of a new path, this is the path of
    /// that file or symbolic link. For [`LocalChangeKind::WouldLoseUntracked`], this is the path
    /// of the directory, as `HEAD`, the index or the target tree name it.
    pub path: BString,
    /// Why the change would be lost.
    pub kind: LocalChangeKind,
}

/// Why a checkout refuses to go ahead because of a [`LocalChange`].
///
/// The kinds correspond to the errors of git's two-way merge (`git read-tree -m -u`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LocalChangeKind {
    /// The file was changed in the worktree (its content, its owner's executable bit, or whether
    /// it is a symbolic link), and the target tree changes or removes it. git: "Entry 'P' not
    /// uptodate. Cannot merge."
    NotUpToDate,
    /// The index differs from both `HEAD` and the target tree at the path, which the target tree
    /// changes: the entry was changed, added or removed (a staged deletion). git:
    /// "Entry 'P' would be overwritten by merge. Cannot merge."
    WouldOverwrite,
    /// A file or symbolic link that is not tracked, or ignored, is at a path the target tree adds,
    /// or at a parent directory of such a path. git: "Untracked working tree file 'P' would be
    /// overwritten by merge."
    UntrackedWouldBeOverwritten,
    /// A file or symbolic link that is not tracked, or ignored, is at a path whose deletion is
    /// staged and that the target tree also removes. git: "Untracked working tree file 'P' would
    /// be removed by merge."
    UntrackedWouldBeRemoved,
    /// A directory is at a path where the target tree has a file, or at a path of `HEAD` or the
    /// index that the target tree removes, and files in it that are not tracked, or ignored,
    /// would be lost. git: "Updating 'P' would lose untracked files in it".
    WouldLoseUntracked,
}

impl fmt::Display for LocalChangeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LocalChangeKind::NotUpToDate => "changed in the worktree",
            LocalChangeKind::WouldOverwrite => "has staged changes",
            LocalChangeKind::UntrackedWouldBeOverwritten => "untracked file would be overwritten",
            LocalChangeKind::UntrackedWouldBeRemoved => "untracked file would be removed",
            LocalChangeKind::WouldLoseUntracked => "untracked files in the directory would be lost",
        })
    }
}

/// An operation in progress in a worktree, which [`switch()`](super::switch()) and
/// [`detach()`](super::detach()) refuse to leave, as `git switch` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Operation {
    /// A merge: `MERGE_HEAD` exists.
    Merge,
    /// `git am`: `rebase-apply/applying` exists.
    Am,
    /// A rebase: `rebase-merge` or `rebase-apply` exists.
    Rebase,
    /// A cherry-pick: `CHERRY_PICK_HEAD` exists.
    CherryPick,
    /// A revert: `REVERT_HEAD` exists.
    Revert,
    /// A sequence of cherry-picks or reverts: `sequencer/todo` exists. git tells them apart by
    /// the first command in the file, which is not read.
    Sequencer,
}

impl fmt::Display for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Operation::Merge => "a merge",
            Operation::Am => "an am session",
            Operation::Rebase => "a rebase",
            Operation::CherryPick => "a cherry-pick",
            Operation::Revert => "a revert",
            Operation::Sequencer => "a cherry-pick or revert",
        })
    }
}

/// Why a filter driver failed, as [`Error::Filter`] and [`Outcome::unfiltered`] report it. The
/// command line of the driver is left out, as configuration values may hold secrets; what the
/// driver itself said went to the standard error of this process.
#[derive(Debug)]
#[non_exhaustive]
pub enum FilterError {
    /// The driver could not be started.
    Start(std::io::Error),
    /// Writing to the driver or reading from it failed.
    Io(std::io::Error),
    /// The driver exited with this status.
    Exit(std::process::ExitStatus),
    /// The filter process answered with this status: `error` for the file, or `abort`, after
    /// which it is not asked to convert any more files that way.
    Status(BString),
    /// The filter process broke the protocol, exited, or delayed the file and did not return it.
    Protocol(String),
    /// The driver is required, but none of its commands applies: the command is empty, or the
    /// filter process does not offer the conversion.
    NotRun,
}

impl fmt::Display for FilterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FilterError::Start(err) => write!(f, "the filter driver could not be started: {err}"),
            FilterError::Io(err) => write!(f, "the filter driver could not be run: {err}"),
            FilterError::Exit(status) => write!(f, "the filter driver failed ({status})"),
            FilterError::Status(status) => {
                write!(f, "the filter process answered with '{status}'")
            }
            FilterError::Protocol(what) => write!(f, "the filter process failed: {what}"),
            FilterError::NotRun => f.write_str("no command of the filter driver applies"),
        }
    }
}

impl std::error::Error for FilterError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FilterError::Start(err) | FilterError::Io(err) => Some(err),
            _ => None,
        }
    }
}

/// A failure of a checkout.
///
/// Unless stated otherwise, neither the index nor the worktree was changed, nor, for
/// [`switch()`](super::switch()) and [`detach()`](super::detach()), `HEAD` and its reflog. After
/// [`Error::Write`], and after [`Error::Index`] when writing the index failed, the worktree was
/// changed but the index still describes the previous tree, and `HEAD` was not changed.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The checkout involves a state or a change that gitperoxide does not support, with the
    /// reason and, where known, the path.
    Unsupported(String),
    /// With [`Mode::Safe`](super::Mode::Safe), the checkout would lose these local changes, ordered
    /// by path as git checks them.
    LocalChanges(Vec<LocalChange>),
    /// With [`Mode::Safe`](super::Mode::Safe), the index has unmerged entries, which need to be
    /// resolved first, as git requires.
    Unmerged,
    /// The path to restore with [`restore()`](super::restore()) is unmerged, and there is no
    /// version to restore: the index is what to restore from, or the tree does not have the path.
    UnmergedPath(BString),
    /// A pattern given to [`restore()`](super::restore()) is not valid, matches nothing, or is not
    /// supported.
    Pattern(crate::index::Error),
    /// The repository is bare, so there is no worktree to check out into.
    NoWorktree,
    /// The index is locked: `index.lock` exists, as another process may be updating the index.
    Locked,
    /// The target tree, or the index at a path to restore with [`restore()`](super::restore()),
    /// contains a path that must not be written to a worktree, such as `.git`, `..`, a name that a
    /// filesystem treats as `.git`, or a symbolic link named `.gitmodules` or a name that a
    /// filesystem treats as such.
    InvalidPath(BoxError),
    /// The given object is not a tree, nor a commit or a tag that leads to one.
    NotATree(gix::ObjectId),
    /// The ref given to [`switch()`](super::switch()) is not a branch: it is not below
    /// `refs/heads/`, does not exist, or is a symbolic ref that leads to no ref.
    NotABranch(gix::refs::FullName),
    /// The object, or the object of the branch, given to [`switch()`](super::switch()) or
    /// [`detach()`](super::detach()) is not a commit, nor a tag that leads to one, or is not in
    /// the repository.
    NotACommit(gix::ObjectId),
    /// An operation is in progress in the worktree, which would be left in an inconsistent state.
    OperationInProgress(Operation),
    /// The branch given to [`switch()`](super::switch()) is checked out, or being rebased or
    /// bisected, in another worktree.
    #[non_exhaustive]
    BranchInUse {
        /// The root of the other worktree, which may no longer exist.
        worktree: PathBuf,
    },
    /// [`switch()`](super::switch()) or [`detach()`](super::detach()) checked out the target's
    /// tree into the index and the worktree, but then failed to append to the reflog of `HEAD`
    /// or to update `HEAD`, which still has its previous value. If appending succeeded and
    /// updating `HEAD` failed, the reflog has the line, as with git.
    #[non_exhaustive]
    HeadNotUpdated {
        /// The outcome of the checkout of the tree.
        outcome: Outcome,
        /// The error that kept `HEAD` from being updated.
        source: BoxError,
    },
    /// The checkout was interrupted before it changed anything. Filter drivers that were running
    /// were stopped.
    Interrupted,
    /// The required filter driver `driver` failed for the file `path`. Nothing was changed: the
    /// files are converted before the first change.
    #[non_exhaustive]
    Filter {
        /// The path relative to the root of the worktree, with `/` as separator.
        path: BString,
        /// The name of the driver, as the `filter` attribute gives it.
        driver: BString,
        /// Why it failed.
        source: FilterError,
    },
    /// While filter drivers ran, the worktree changed at `path`, or at one of its parents, which
    /// the checkout removes, writes or replaces. Nothing was changed: what the checkout decided
    /// may no longer hold.
    #[non_exhaustive]
    ChangedMeanwhile {
        /// The path relative to the root of the worktree, with `/` as separator.
        path: BString,
    },
    /// Some files could not be written, or a directory in the way of a file could not be
    /// emptied. The index was not written, so it still describes the previous tree; `git status`
    /// shows the files that were changed as modifications.
    ///
    /// Where a file could not be written, the other deletions and writes were carried out.
    /// Where a directory could not be emptied, or changed since it was checked, the checkout
    /// stopped there: the files of removed paths were removed, but no file was written, and
    /// directories after it were not touched.
    #[non_exhaustive]
    Write {
        /// The files that could not be written, or could not be removed to be written again, or
        /// the entry of a directory in the way of a file that could not be removed.
        failed: Vec<PathError>,
        /// The files of the previous tree that could not be removed.
        not_removed: Vec<PathError>,
    },
    /// Acquiring the index lock failed for another reason than an existing lock.
    Lock(BoxError),
    /// Reading `HEAD` failed, or, for [`switch()`](super::switch()) and
    /// [`detach()`](super::detach()), reading another ref or locking `HEAD`, as when `HEAD.lock`
    /// exists.
    Head(BoxError),
    /// Reading or writing the index failed.
    Index(BoxError),
    /// Reading an object from the repository failed.
    Objects(BoxError),
    /// Comparing the index with the worktree failed.
    Status(BoxError),
    /// Reading attributes or preparing the conversion of a file to the worktree failed.
    Attributes(BoxError),
    /// Inspecting the worktree failed.
    Worktree(std::io::Error),
}

impl Error {
    pub(crate) fn boxed<E>(variant: fn(BoxError) -> Error) -> impl FnOnce(E) -> Error
    where
        E: Into<BoxError>,
    {
        move |err| variant(err.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unsupported(what) => write!(f, "not supported: {what}"),
            Error::LocalChanges(changes) => {
                f.write_str("the checkout would lose local changes: ")?;
                for (index, LocalChange { path, kind }) in changes.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "'{path}' ({kind})")?;
                }
                Ok(())
            }
            Error::Unmerged => {
                f.write_str("the index has unmerged entries; resolve them before checking out")
            }
            Error::UnmergedPath(path) => {
                write!(
                    f,
                    "'{path}' is unmerged, and there is no version of it to restore"
                )
            }
            Error::Pattern(_) => f.write_str("the paths to restore could not be selected"),
            Error::NoWorktree => f.write_str("the repository has no worktree"),
            Error::Locked => {
                f.write_str("the index is locked by another process (index.lock exists)")
            }
            Error::InvalidPath(_) => {
                f.write_str("the target tree or the index contains an invalid path")
            }
            Error::NotATree(id) => write!(f, "{id} does not lead to a tree"),
            Error::NotABranch(name) => write!(f, "{name} is not a branch"),
            Error::NotACommit(id) => write!(f, "{id} does not lead to a commit"),
            Error::OperationInProgress(operation) => {
                write!(f, "cannot switch while {operation} is in progress")
            }
            Error::BranchInUse { worktree } => write!(
                f,
                "the branch is used by the worktree at {}",
                worktree.display()
            ),
            Error::HeadNotUpdated { .. } => f.write_str(
                "the index and the worktree were checked out, but HEAD could not be updated",
            ),
            Error::Interrupted => f.write_str("interrupted"),
            Error::Filter { path, driver, .. } => {
                write!(f, "the filter driver '{driver}' failed for '{path}'")
            }
            Error::ChangedMeanwhile { path } => write!(
                f,
                "'{path}' changed in the worktree while the filter drivers ran"
            ),
            Error::Write {
                failed,
                not_removed,
            } => {
                f.write_str("could not write ")?;
                write_paths(f, failed)?;
                if !not_removed.is_empty() {
                    f.write_str("; could not remove ")?;
                    write_paths(f, not_removed)?;
                }
                Ok(())
            }
            Error::Lock(_) => f.write_str("could not lock the index"),
            Error::Head(_) => f.write_str("could not read HEAD"),
            Error::Index(_) => f.write_str("could not read or write the index"),
            Error::Objects(_) => f.write_str("could not read an object"),
            Error::Status(_) => f.write_str("could not compare the index with the worktree"),
            Error::Attributes(_) => f.write_str("could not determine how files are converted"),
            Error::Worktree(_) => f.write_str("could not inspect the worktree"),
        }
    }
}

fn write_paths(f: &mut fmt::Formatter<'_>, paths: &[PathError]) -> fmt::Result {
    for (index, PathError { path, error }) in paths.iter().enumerate() {
        if index > 0 {
            f.write_str(", ")?;
        }
        write!(f, "'{path}' ({error})")?;
    }
    Ok(())
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::InvalidPath(err)
            | Error::Lock(err)
            | Error::Head(err)
            | Error::Index(err)
            | Error::Objects(err)
            | Error::Status(err)
            | Error::Attributes(err)
            | Error::HeadNotUpdated { source: err, .. } => Some(err.as_ref()),
            Error::Worktree(err) => Some(err),
            Error::Pattern(err) => Some(err),
            Error::Filter { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<crate::worktrees::Error> for Error {
    fn from(err: crate::worktrees::Error) -> Self {
        match err {
            crate::worktrees::Error::Unsupported(what) => Error::Unsupported(what),
            crate::worktrees::Error::Ref(err) => Error::Head(err),
        }
    }
}

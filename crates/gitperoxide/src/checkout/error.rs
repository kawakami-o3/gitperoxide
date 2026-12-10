use std::fmt;

use gix::bstr::BString;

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
    /// that file or symbolic link.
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
}

impl fmt::Display for LocalChangeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LocalChangeKind::NotUpToDate => "changed in the worktree",
            LocalChangeKind::WouldOverwrite => "has staged changes",
            LocalChangeKind::UntrackedWouldBeOverwritten => "untracked file would be overwritten",
            LocalChangeKind::UntrackedWouldBeRemoved => "untracked file would be removed",
        })
    }
}

/// A failure of a checkout.
///
/// Unless stated otherwise, neither the index nor the worktree was changed. After
/// [`Error::Write`], and after [`Error::Index`] when writing the index failed, the worktree was
/// changed but the index still describes the previous tree.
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
    /// The repository is bare, so there is no worktree to check out into.
    NoWorktree,
    /// The index is locked: `index.lock` exists, as another process may be updating the index.
    Locked,
    /// The target tree contains a path that must not be written to a worktree, such as `.git`,
    /// `..`, a name that a filesystem treats as `.git`, or a symbolic link named `.gitmodules`
    /// or a name that a filesystem treats as such.
    InvalidPath(BoxError),
    /// The given object is not a tree, nor a commit or a tag that leads to one.
    NotATree(gix::ObjectId),
    /// The checkout was interrupted before it changed anything.
    Interrupted,
    /// Some files could not be written. The other deletions and writes were carried out, but the
    /// index was not written, so it still describes the previous tree; `git status` shows the
    /// files that were changed as modifications.
    #[non_exhaustive]
    Write {
        /// The files that could not be written, or could not be removed to be written again.
        failed: Vec<PathError>,
        /// The files of the previous tree that could not be removed.
        not_removed: Vec<PathError>,
    },
    /// Acquiring the index lock failed for another reason than an existing lock.
    Lock(BoxError),
    /// Reading `HEAD` failed.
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
            Error::NoWorktree => f.write_str("the repository has no worktree"),
            Error::Locked => {
                f.write_str("the index is locked by another process (index.lock exists)")
            }
            Error::InvalidPath(_) => f.write_str("the target tree contains an invalid path"),
            Error::NotATree(id) => write!(f, "{id} does not lead to a tree"),
            Error::Interrupted => f.write_str("interrupted"),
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
            | Error::Attributes(err) => Some(err.as_ref()),
            Error::Worktree(err) => Some(err),
            _ => None,
        }
    }
}

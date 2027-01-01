use std::fmt;

use gix::bstr::BString;

use crate::checkout::{self, FilterError};

type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// A failure to update the index or to write a tree. The index was not changed, and no file was
/// deleted.
///
/// Blobs written before the failure may stay in the object database, where nothing refers to
/// them.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The operation involves a state that gitperoxide does not support, with the reason and,
    /// where known, the path.
    Unsupported(String),
    /// The repository is bare, so its index has no worktree.
    NoWorktree,
    /// The index is locked: `index.lock` exists, as another process may be updating the index.
    Locked,
    /// The path must not be in an index, such as one with an empty component, `.git`, `..`, a
    /// name that a filesystem treats as `.git`, or a symbolic link named `.gitmodules`.
    #[non_exhaustive]
    InvalidPath {
        /// The path as given.
        path: BString,
        /// What is wrong with it.
        source: BoxError,
    },
    /// Nothing is in the worktree at the path to add.
    NotFound(BString),
    /// The path is not one of this worktree: one of its parents is a symbolic link, is not a
    /// directory, or is the directory of a submodule or of another repository.
    #[non_exhaustive]
    Beyond {
        /// The path to add, or to delete.
        path: BString,
        /// The parent.
        parent: BString,
    },
    /// The index has no entry at the path to remove.
    NotInIndex(BString),
    /// The pattern is not valid: it is empty, leads out of the worktree, or has magic that git does
    /// not know.
    #[non_exhaustive]
    InvalidPattern {
        /// The pattern as given.
        pattern: BString,
        /// What is wrong with it.
        source: BoxError,
    },
    /// The pattern matches neither a file to add nor an entry, nor a path of the tree to reset to
    /// or to restore from, or it names something in another case than the index has it in, with
    /// `core.ignoreCase`.
    Unmatched(BString),
    /// Patterns name these paths, which are ignored: files and directories, or submodules that
    /// have moved and whose `submodule.<name>.ignore` is `all`. See
    /// [`Prepare::add_ignored()`](super::Prepare::add_ignored).
    Ignored(Vec<BString>),
    /// Removing the entry would lose what is staged, which `HEAD` does not have.
    ///
    /// For [`Prepare::unstage()`](super::Prepare::unstage) and
    /// [`Prepare::reset_to()`](super::Prepare::reset_to), the patterns do not select it, but a path
    /// that they select leaves no room for it. For the others, it is a path that was given.
    ///
    /// For [`Prepare::remove()`](super::Prepare::remove), the worktree does not have it either; see
    /// [`Prepare::discard_staged()`](super::Prepare::discard_staged). For
    /// [`Prepare::remove_file()`](super::Prepare::remove_file), see
    /// [`Prepare::discard_changes()`](super::Prepare::discard_changes).
    StagedChanges(BString),
    /// The file to delete has changes that are not in the index, or for an unmerged path, is none
    /// of its versions. See [`Prepare::discard_changes()`](super::Prepare::discard_changes).
    LocalChanges(BString),
    /// The object given to [`Prepare::add_entry()`](super::Prepare::add_entry) is not in the
    /// repository, or is of another kind than the entry needs.
    #[non_exhaustive]
    InvalidObject {
        /// The path of the entry.
        path: BString,
        /// The object.
        id: gix::ObjectId,
    },
    /// The index has unmerged entries, such as the one at this path, so it has no tree.
    Unmerged(BString),
    /// The index has entries that cannot make a tree: they are not in order, or a path is in it
    /// twice, or both as a file and as a directory.
    InvalidIndex(String),
    /// The entry at the path has a mode or an object that a tree cannot have, or its object is
    /// not in the repository.
    #[non_exhaustive]
    InvalidEntry {
        /// The path of the entry.
        path: BString,
        /// What is wrong with it.
        reason: String,
    },
    /// The operation was interrupted. Filter drivers that were running were stopped.
    Interrupted,
    /// The required filter driver `driver` failed for the file `path`.
    #[non_exhaustive]
    Filter {
        /// The path relative to the root of the worktree, with `/` as separator.
        path: BString,
        /// The name of the driver, as the `filter` attribute gives it.
        driver: BString,
        /// Why it failed.
        source: FilterError,
    },
    /// Acquiring the index lock failed for another reason than an existing lock.
    Lock(BoxError),
    /// Reading `HEAD` failed.
    Head(BoxError),
    /// Reading or writing the index failed.
    Index(BoxError),
    /// Reading the rules for ignored files failed.
    Ignore(BoxError),
    /// Reading or writing an object failed.
    Objects(BoxError),
    /// Reading attributes or converting a file failed. This is also the error for a file whose
    /// line endings would not survive a checkout with `core.safecrlf=true`.
    Convert(BoxError),
    /// Reading a file or directory of the worktree failed.
    #[non_exhaustive]
    Worktree {
        /// The path being updated, if the failure is about one.
        path: Option<BString>,
        /// What went wrong.
        source: std::io::Error,
    },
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
            Error::NoWorktree => f.write_str("the repository has no worktree"),
            Error::Locked => {
                f.write_str("the index is locked by another process (index.lock exists)")
            }
            Error::InvalidPath { path, .. } => write!(f, "'{path}' is not a valid path"),
            Error::NotFound(path) => write!(f, "'{path}' is not in the worktree"),
            Error::Beyond { path, parent } => write!(
                f,
                "'{path}' is not in this worktree: '{parent}' is a symbolic link, not a \
                 directory, or another repository"
            ),
            Error::NotInIndex(path) => write!(f, "'{path}' is not in the index"),
            Error::InvalidPattern { pattern, .. } => {
                write!(f, "'{pattern}' is not a valid pattern")
            }
            Error::Unmatched(pattern) => write!(f, "the pattern '{pattern}' matches nothing"),
            Error::Ignored(paths) => {
                f.write_str("ignored paths are named:")?;
                for (index, path) in paths.iter().enumerate() {
                    let comma = if index == 0 { "" } else { "," };
                    write!(f, "{comma} '{path}'")?;
                }
                Ok(())
            }
            Error::StagedChanges(path) => write!(
                f,
                "'{path}' has staged changes that HEAD does not have, which would be lost"
            ),
            Error::LocalChanges(path) => write!(
                f,
                "the file '{path}' has changes that the index does not have, which would be lost"
            ),
            Error::InvalidObject { path, id } => {
                write!(f, "{id} cannot be the object of the entry '{path}'")
            }
            Error::Unmerged(path) => write!(f, "'{path}' is unmerged"),
            Error::InvalidIndex(what) => write!(f, "the index cannot make a tree: {what}"),
            Error::InvalidEntry { path, reason } => {
                write!(f, "the entry '{path}' cannot be in a tree: {reason}")
            }
            Error::Interrupted => f.write_str("interrupted"),
            Error::Filter { path, driver, .. } => {
                write!(f, "the filter driver '{driver}' failed for '{path}'")
            }
            Error::Lock(_) => f.write_str("could not lock the index"),
            Error::Head(_) => f.write_str("could not read HEAD"),
            Error::Index(_) => f.write_str("could not read or write the index"),
            Error::Ignore(_) => f.write_str("could not read the rules for ignored files"),
            Error::Objects(_) => f.write_str("could not read or write an object"),
            Error::Convert(_) => f.write_str("could not convert a file as git stores it"),
            Error::Worktree {
                path: Some(path), ..
            } => write!(f, "could not read '{path}' in the worktree"),
            Error::Worktree { path: None, .. } => f.write_str("could not read the worktree"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::InvalidPath { source: err, .. }
            | Error::InvalidPattern { source: err, .. }
            | Error::Lock(err)
            | Error::Head(err)
            | Error::Index(err)
            | Error::Ignore(err)
            | Error::Objects(err)
            | Error::Convert(err) => Some(err.as_ref()),
            Error::Worktree { source, .. } => Some(source),
            Error::Filter { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// The errors of the parts shared with the checkout.
impl From<checkout::Error> for Error {
    fn from(err: checkout::Error) -> Self {
        use checkout::Error as E;
        match err {
            E::Unsupported(what) => Error::Unsupported(what),
            E::NoWorktree => Error::NoWorktree,
            E::Locked => Error::Locked,
            E::Interrupted => Error::Interrupted,
            E::Filter {
                path,
                driver,
                source,
            } => Error::Filter {
                path,
                driver,
                source,
            },
            E::Lock(err) => Error::Lock(err),
            E::Head(err) => Error::Head(err),
            E::Index(err) => Error::Index(err),
            E::Objects(err) => Error::Objects(err),
            E::Attributes(err) => Error::Convert(err),
            E::Worktree(source) => Error::Worktree { path: None, source },
            other => Error::Convert(other.into()),
        }
    }
}

//! The error type of merges.

use std::fmt;

use gix::bstr::BString;

use crate::ref_update::BoxError;

/// Why a merge failed, and what it changed before.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The repository, its configuration or the commits need something gitperoxide does not
    /// support. Nothing was changed.
    Unsupported(String),
    /// The checkout refused or failed. The index and the refs are unchanged. So is the worktree,
    /// unless it failed as it wrote files ([`checkout::Error::Write`](crate::checkout::Error::Write))
    /// or the index after them ([`checkout::Error::Index`](crate::checkout::Error::Index)): the
    /// files that were written then count as local changes, with which another merge is refused.
    /// Where it depends on the merged files, `ORIG_HEAD` was written before, and for a merge commit
    /// its objects.
    Checkout(crate::checkout::Error),
    /// Nothing has this name, or not in a way that [a merge takes](super#what-is-merged). Nothing
    /// was changed.
    NotFound(BString),
    /// What has this name does not lead to a commit. Nothing was changed.
    NotACommit(BString),
    /// The commits have no history in common. Nothing was changed.
    UnrelatedHistories,
    /// `HEAD` cannot be moved forward, which [`FastForward::Only`](super::FastForward::Only) or
    /// `merge.ff=only` asks for. Nothing was changed.
    #[non_exhaustive]
    NotFastForward {
        /// The commit of `HEAD`.
        head: gix::ObjectId,
        /// The commit to merge.
        theirs: gix::ObjectId,
    },
    /// Both sides changed the same. Nothing was changed.
    #[non_exhaustive]
    Conflicts {
        /// The paths with a conflict, sorted.
        paths: Vec<BString>,
    },
    /// The index has changes, which a merge that makes a commit would take into it, or lose.
    /// Nothing was changed, except for `ORIG_HEAD` and unreferenced objects if the index changed
    /// during the merge.
    #[non_exhaustive]
    Staged {
        /// The paths that differ from `HEAD`, sorted.
        paths: Vec<BString>,
    },
    /// The message of the merge commit is empty once it is cleaned up. Nothing was changed.
    EmptyMessage,
    /// There is no name or e-mail address for the author or the committer of the merge commit, or
    /// one that git does not write as it is, or `GIT_AUTHOR_DATE` or `GIT_COMMITTER_DATE` has
    /// another form than `@<seconds> <+hhmm>`. Nothing was changed.
    Identity(String),
    /// The merge was interrupted. The worktree, the index and the branch are unchanged.
    Interrupted,
    /// Objects or refs could not be read, or objects could not be written. Only unreferenced
    /// objects may have been written.
    Objects(BoxError),
    /// `ORIG_HEAD` could not be written. Only unreferenced objects may have been written.
    OrigHead(BoxError),
    /// `HEAD` or the ref to move could not be locked, or it changed since it was read. Only
    /// unreferenced objects may have been written.
    Ref(BoxError),
    /// The index and the worktree were checked out, but a reflog or the ref could not be written.
    /// [`reset::soft()`](crate::reset::soft()) to `new` completes the merge.
    #[non_exhaustive]
    NotUpdated {
        /// The commit that the ref was to be moved to.
        new: gix::ObjectId,
        /// What the checkout did.
        checkout: crate::checkout::Outcome,
        /// What failed.
        source: BoxError,
    },
}

impl Error {
    /// Wrap an error of reading or writing objects.
    pub(super) fn objects(err: impl Into<BoxError>) -> Error {
        Error::Objects(err.into())
    }
}

impl From<crate::checkout::Error> for Error {
    fn from(err: crate::checkout::Error) -> Self {
        match err {
            crate::checkout::Error::Interrupted => Error::Interrupted,
            err => Error::Checkout(err),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unsupported(what) => write!(f, "not supported: {what}"),
            Error::Checkout(_) => f.write_str("the checkout failed"),
            Error::NotFound(name) => write!(f, "'{name}' names nothing to merge"),
            Error::NotACommit(name) => write!(f, "'{name}' does not lead to a commit"),
            Error::UnrelatedHistories => {
                f.write_str("the commits to merge have no history in common")
            }
            Error::NotFastForward { head, theirs } => {
                write!(f, "{head} cannot be fast-forwarded to {theirs}")
            }
            Error::Conflicts { paths } => write!(f, "the merge conflicts in {}", Paths(paths)),
            Error::Staged { paths } => write!(f, "the index has changes to {}", Paths(paths)),
            Error::EmptyMessage => f.write_str("the message of the merge commit is empty"),
            Error::Identity(what) => write!(f, "cannot make a merge commit: {what}"),
            Error::Interrupted => f.write_str("the merge was interrupted"),
            Error::Objects(_) => f.write_str("could not read or write the repository"),
            Error::OrigHead(_) => f.write_str("could not write ORIG_HEAD"),
            Error::Ref(_) => f.write_str("could not lock the ref to update"),
            Error::NotUpdated { .. } => {
                f.write_str("the worktree was checked out, but the refs could not be updated")
            }
        }
    }
}

/// Shows the first path and how many others there are.
struct Paths<'a>(&'a [BString]);

impl fmt::Display for Paths<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            [] => f.write_str("no path"),
            [path] => write!(f, "'{path}'"),
            [path, others @ ..] => write!(f, "'{path}' and {} more", others.len()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Checkout(err) => Some(err),
            Error::Objects(err)
            | Error::OrigHead(err)
            | Error::Ref(err)
            | Error::NotUpdated { source: err, .. } => Some(err.as_ref()),
            _ => None,
        }
    }
}

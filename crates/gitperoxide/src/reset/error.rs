//! The error type of resets.

use std::fmt;

use crate::ref_update::BoxError;

/// Why a reset failed, and what it changed before.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The repository or its configuration needs something gitperoxide does not support. Nothing
    /// was changed. What only the update of the index or the checkout finds, such as attributes, is
    /// in [`Error::Index`] or [`Error::Checkout`].
    Unsupported(String),
    /// [`soft()`](super::soft()) was used during a merge or with unmerged entries in the index,
    /// where git refuses it too. Nothing was changed.
    SoftInMerge,
    /// The repository has no worktree, the target is not a commit, or the checkout of
    /// [`hard()`](super::hard()) failed. Nothing was changed, except as
    /// [`checkout::Error`](crate::checkout::Error) says for a checkout that failed on the way.
    Checkout(crate::checkout::Error),
    /// [`mixed()`](super::mixed()) could not update the index. Nothing was changed.
    Index(crate::index::Error),
    /// `HEAD`, the ref to move or `ORIG_HEAD` is locked or cannot be read, or `HEAD` changed since
    /// it was read. Nothing was changed.
    Ref(BoxError),
    /// The index and the worktree were reset, as far as the kind of reset does that, but
    /// `ORIG_HEAD`, a reflog or the ref could not be written, although the refs were locked
    /// before. The state of an operation in progress was removed, as with git, so that what is
    /// committed next is no merge of what the reset discarded.
    #[non_exhaustive]
    NotUpdated {
        /// What the checkout of [`hard()`](super::hard()) did.
        checkout: Option<crate::checkout::Outcome>,
        /// What failed.
        source: BoxError,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unsupported(what) => write!(f, "not supported: {what}"),
            Error::SoftInMerge => f.write_str("cannot do a soft reset in the middle of a merge"),
            Error::Checkout(_) => f.write_str("the checkout failed"),
            Error::Index(_) => f.write_str("the index could not be reset"),
            Error::Ref(_) => f.write_str("could not lock the refs to update"),
            Error::NotUpdated { .. } => f.write_str("the refs could not be updated"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Checkout(err) => Some(err),
            Error::Index(err) => Some(err),
            Error::Ref(err) | Error::NotUpdated { source: err, .. } => Some(err.as_ref()),
            Error::Unsupported(_) | Error::SoftInMerge => None,
        }
    }
}

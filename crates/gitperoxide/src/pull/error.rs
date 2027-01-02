//! The error type of pulls.

use std::fmt;

use gix::bstr::BString;

use crate::ref_update::BoxError;

/// Why there is nothing to merge.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NoMergeReason {
    /// `HEAD` is detached, and the remote's fetch refspecs name no single ref to merge.
    Detached,
    /// The branch has no upstream (`branch.<name>.merge`), and the remote's fetch refspecs name no
    /// single ref to merge, or there is no remote to fetch from.
    NoUpstream,
    /// `branch.<name>.merge` names this ref, which the remote does not have.
    UpstreamNotFetched(BString),
}

/// Why a pull failed, and what it changed before.
///
/// The messages show neither URLs nor values of settings, which may have credentials in them.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The repository or its configuration needs something gitperoxide does not support. Nothing
    /// was changed.
    Unsupported(String),
    /// The fetch failed. Only `FETCH_HEAD` may have changed: it is emptied before connecting.
    Fetch(crate::fetch::Error),
    /// The fetch could not update every ref, as its outcome says, so nothing was merged.
    FetchIncomplete(Box<crate::fetch::Outcome>),
    /// There is no single ref to merge. What the fetch changed remains.
    NoMergeCandidates(NoMergeReason),
    /// More than one ref is to be merged, as when `branch.<name>.merge` is set more than once.
    /// They are named as on the remote. What the fetch changed remains.
    MultipleMergeHeads(Vec<BString>),
    /// `HEAD` and the fetched commit have diverged. What the fetch changed remains.
    NotFastForward {
        /// The commit of `HEAD`.
        head: gix::ObjectId,
        /// The commit to merge.
        fetched: gix::ObjectId,
    },
    /// The checkout refused or failed. The worktree is unchanged, unless it failed as it wrote
    /// files ([`checkout::Error::Write`](crate::checkout::Error::Write)) or the index after them
    /// ([`checkout::Error::Index`](crate::checkout::Error::Index)). Refusals that do not depend
    /// on what is fetched come before the fetch, and change nothing; the others come after it,
    /// and with [`Mode::Safe`](crate::checkout::Mode::Safe) after `ORIG_HEAD` was written, as git
    /// writes it.
    Checkout(crate::checkout::Error),
    /// `ORIG_HEAD` could not be written. Nothing was changed after the fetch.
    OrigHead(BoxError),
    /// `HEAD` or the ref to move could not be locked, or it changed since it was read, or with
    /// [`Mode::Force`](crate::checkout::Mode::Force), `ORIG_HEAD` is locked or cannot be read.
    /// Nothing was changed after the fetch.
    Ref(BoxError),
    /// The index and the worktree were checked out, but `ORIG_HEAD`, a reflog or the ref could
    /// not be written.
    NotUpdated {
        /// What the checkout did.
        checkout: crate::checkout::Outcome,
        /// What failed.
        source: BoxError,
    },
    /// Objects could not be read.
    Objects(BoxError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unsupported(what) => write!(f, "not supported: {what}"),
            Error::Fetch(_) => f.write_str("the fetch failed"),
            Error::FetchIncomplete(_) => f.write_str("the fetch did not update every ref"),
            Error::NoMergeCandidates(NoMergeReason::Detached) => {
                f.write_str("HEAD is detached, and there is no single ref to merge")
            }
            Error::NoMergeCandidates(NoMergeReason::NoUpstream) => {
                f.write_str("the branch has no upstream to merge")
            }
            Error::NoMergeCandidates(NoMergeReason::UpstreamNotFetched(name)) => write!(
                f,
                "the upstream '{name}' of the branch was not fetched, as the remote has no such ref"
            ),
            Error::MultipleMergeHeads(_) => f.write_str("cannot fast-forward to more than one ref"),
            Error::NotFastForward { head, fetched } => {
                write!(f, "{head} cannot be fast-forwarded to {fetched}")
            }
            Error::Checkout(_) => f.write_str("the checkout failed"),
            Error::OrigHead(_) => f.write_str("could not write ORIG_HEAD"),
            Error::Ref(_) => f.write_str("could not lock the ref to update"),
            Error::NotUpdated { .. } => {
                f.write_str("the worktree was checked out, but the refs could not be updated")
            }
            Error::Objects(_) => f.write_str("could not read the local repository"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Fetch(err) => Some(err),
            Error::Checkout(err) => Some(err),
            Error::OrigHead(err)
            | Error::Ref(err)
            | Error::NotUpdated { source: err, .. }
            | Error::Objects(err) => Some(err.as_ref()),
            _ => None,
        }
    }
}

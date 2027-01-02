//! Moving `HEAD`, the index and the worktree to a commit that has the one of `HEAD`, as git's merge
//! does where there is nothing to merge but a fast-forward. [`pull`](crate::pull) does it too.

use std::sync::atomic::AtomicBool;

use gix::bstr::BStr;

use crate::checkout::{self, Mode};
use crate::head_update::{HeadUpdate, LockError};
use crate::ref_update::BoxError;

/// The reflog message of `ORIG_HEAD` that git's merge writes.
pub(crate) const ORIG_HEAD_MESSAGE: &str = "updating ORIG_HEAD";

/// The files that git removes from the git directory after a merge (`remove_merge_branch_state`).
const MERGE_STATE: [&str; 4] = ["MERGE_LABELS", "MERGE_MSG", "MERGE_MODE", "MERGE_RR"];

/// Why it failed.
pub(crate) enum Error {
    Checkout(checkout::Error),
    /// `ORIG_HEAD` could not be written.
    OrigHead(BoxError),
    /// The ref to move could not be locked, or a reflog cannot be written.
    Ref(BoxError),
    /// The index and the worktree were checked out, but a reflog or the ref could not be written.
    NotUpdated {
        checkout: checkout::Outcome,
        source: BoxError,
    },
}

impl From<LockError> for Error {
    fn from(err: LockError) -> Self {
        match err {
            LockError::Ref(err) => Error::Ref(err),
            LockError::Head(err) => Error::Checkout(err),
        }
    }
}

/// Moves `HEAD`, the index and the worktree forward, keeping local changes.
pub(crate) struct Forward<'a, 'repo> {
    pub(crate) repo: &'repo gix::Repository,
    pub(crate) head: &'a HeadUpdate<'repo>,
    /// The tree of `HEAD`, which is empty if it is unborn.
    pub(crate) head_tree: gix::ObjectId,
    pub(crate) run_filters: bool,
}

impl Forward<'_, '_> {
    /// Check out the tree of `commit`, which a filter process gets with `for_filters`.
    fn checkout(
        &self,
        commit: gix::ObjectId,
        for_filters: bool,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<checkout::Outcome, Error> {
        let (commit, tree) =
            checkout::commit_and_tree(self.repo, commit).map_err(Error::Checkout)?;
        checkout::commit_over(
            self.repo,
            self.head_tree,
            tree,
            (None, for_filters.then_some(commit)),
            (Mode::Safe, self.run_filters),
            progress,
            should_interrupt,
        )
        .map_err(Error::Checkout)
    }

    /// Nothing to merge into `head`, the commit of `HEAD`: only `ORIG_HEAD` is written.
    pub(crate) fn up_to_date(&self, head: gix::ObjectId) -> Result<(), Error> {
        self.head
            .write_orig_head(head, ORIG_HEAD_MESSAGE)
            .map_err(Error::OrigHead)?;
        remove_state(self.head);
        Ok(())
    }

    /// Move from `head` forward to `merged`, with the reflog line `message`.
    pub(crate) fn fast_forward(
        &self,
        head: gix::ObjectId,
        merged: gix::ObjectId,
        message: &BStr,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<checkout::Outcome, Error> {
        let locked = self.head.lock(Some(merged))?;
        let lines = self.head.lines(merged, message).map_err(Error::Ref)?;
        self.head
            .write_orig_head(head, ORIG_HEAD_MESSAGE)
            .map_err(Error::OrigHead)?;
        let outcome = self.checkout(merged, true, progress, should_interrupt)?;
        let outcome = updated(outcome, || {
            lines.append()?;
            locked.commit()
        })?;
        remove_state(self.head);
        Ok(outcome)
    }

    /// Create the unborn branch at `merged`. git's pull tells a filter process about the commit
    /// (`for_filters`), and its merge does not.
    pub(crate) fn initial(
        &self,
        merged: gix::ObjectId,
        for_filters: bool,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<checkout::Outcome, Error> {
        let locked = self.head.lock(Some(merged))?;
        let lines = self
            .head
            .lines(merged, "initial pull".into())
            .map_err(Error::Ref)?;
        let outcome = self.checkout(merged, for_filters, progress, should_interrupt)?;
        updated(outcome, || {
            lines.append()?;
            locked.commit()
        })
    }
}

/// Remove what an earlier merge left in the git directory, as git does after a merge.
pub(crate) fn remove_state(head: &HeadUpdate<'_>) {
    head.remove_files(&MERGE_STATE);
    head.remove_ref("AUTO_MERGE");
}

/// Write the refs with `write` after the checkout, whose `outcome` the error has if that fails.
pub(crate) fn updated(
    outcome: checkout::Outcome,
    write: impl FnOnce() -> Result<(), BoxError>,
) -> Result<checkout::Outcome, Error> {
    match write() {
        Ok(()) => Ok(outcome),
        Err(source) => Err(Error::NotUpdated {
            checkout: outcome,
            source,
        }),
    }
}

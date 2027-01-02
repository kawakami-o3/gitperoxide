//! Resetting `HEAD`, the index and the worktree to a commit.
//!
//! ```no_run
//! use gitperoxide::reset::{self, Target};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let repo = gix::open(".")?;
//! let interrupt = std::sync::atomic::AtomicBool::new(false);
//! // Discard all changes to tracked files.
//! reset::hard(&repo, Target::Head).execute(&mut gix::progress::Discard, &interrupt)?;
//! # Ok(()) }
//! ```
//!
//! | | `HEAD` | index | worktree | as |
//! |---|---|---|---|---|
//! | [`soft()`] | moved | | | `git reset --soft` |
//! | [`mixed()`] | moved | reset | | `git reset --mixed --no-refresh` |
//! | [`hard()`] | moved | reset | reset | `git reset --hard` |
//!
//! The branch that `HEAD` refers to is moved, or `HEAD` itself if it is detached. Nothing checks
//! whether commits are lost: those that no other ref leads to are found through `ORIG_HEAD` and the
//! reflogs. To take single paths out of the index, see [`index`](mod@crate::index).
//!
//! # What is written
//!
//! - **The index**, by [`mixed()`]: an entry whose blob and mode the commit has too stays as it is,
//!   with its assume-unchanged and skip-worktree marks. Others are replaced or removed, among them
//!   unmerged ones, and a replaced one keeps its skip-worktree mark.
//! - **The index and the worktree**, by [`hard()`]: as [`checkout::tree()`] does with
//!   [`Mode::Force`](crate::checkout::Mode::Force), which describes what happens to files that are
//!   not tracked, and which entries are refused.
//! - **`ORIG_HEAD`** is set to the commit that `HEAD` had, or removed if `HEAD` was unborn.
//! - **The ref**, with the reflog line `reset: moving to HEAD` or `reset: moving to <id>` for it
//!   and for `HEAD`. Where the commit stays the same, only `HEAD` gets the line, and only if it
//!   refers to a branch.
//! - **The state of an operation in progress** is removed after that, by all three: `MERGE_HEAD`,
//!   `MERGE_MSG`, `MERGE_MODE`, `MERGE_LABELS`, `MERGE_RR`, `SQUASH_MSG`, `AUTO_MERGE`,
//!   `CHERRY_PICK_HEAD` and `REVERT_HEAD`. A reset thus gives up a merge, or a cherry-pick or
//!   revert of a single commit. Of several commits, it gives up the current one, and
//!   `git cherry-pick --continue` goes on with the others: `sequencer` is removed only with the
//!   last one. A rebase, `git am` and a bisection stay in progress. As with git, a file that cannot be
//!   removed does not fail the reset.
//!
//! With an unborn `HEAD`, [`Target::Head`] stands for an empty tree: the index is emptied, and with
//! [`hard()`], its files are removed. No ref is written then.
//!
//! `HEAD`, the ref to move and `ORIG_HEAD` are locked first, and written last. If anything fails
//! before the index or the worktree is changed, everything is as it was.
//!
//! # What is refused
//!
//! - [`soft()`] during a merge or with unmerged entries ([`Error::SoftInMerge`]), and [`mixed()`]
//!   and [`hard()`] in a bare repository, as with git
//! - `MERGE_AUTOSTASH` in the git directory, which git turns into a stash entry
//! - a `HEAD` that refers to a ref outside `refs/heads/`, or through more than one symbolic ref
//! - hooks that git would run (`reference-transaction`, and except for [`soft()`],
//!   `post-index-change`), unless [`Prepare::skip_hooks()`] is used
//! - a reflog line to write where the configured committer is empty or has characters that git
//!   removes
//! - a repository that gix does not fully trust, `core.sharedRepository`, and
//!   `extensions.compatObjectFormat`; except for [`soft()`], also what an
//!   [update of the index](crate::index#what-is-not-supported) or a
//!   [checkout](crate::checkout#what-is-not-supported) refuses
//! - a `submodule.recurse` that is not a boolean, on which git fails
//!
//! # Differences from git
//!
//! - [`mixed()`] does not look at the files, as with `--no-refresh`, since that may run filter
//!   drivers. `git status` shows the same, but `git diff-files`, which only looks at metadata,
//!   lists files that have the content of their entry until something refreshes the index.
//! - [`mixed()`] replaces an intent-to-add entry that the commit has as an empty file. git leaves
//!   the entry as it is.
//! - `HEAD`, the ref and `ORIG_HEAD` are locked before anything is changed, and nothing is if that
//!   fails. git locks them after the index was written: if the ref is locked then, only the index
//!   and the worktree are reset, and an `ORIG_HEAD` that is locked or broken is left as it is.
//! - Where the repository has packed refs and a branch moves to another commit, `packed-refs` is
//!   locked as long as the ref. A `git pack-refs` at the same time fails then, and a
//!   `packed-refs.lock` stops the reset before anything is changed.
//! - [`mixed()`] does not record the unmerged entries that it removes, with which
//!   `git checkout --merge <file>` brings a conflict back.
//! - [`hard()`] fails if the commit of `HEAD` or its tree is missing, before anything is changed.
//! - An `ORIG_HEAD` that is a symbolic ref is replaced, where git changes the ref it refers to.
//!   `CHERRY_PICK_HEAD`, `REVERT_HEAD` and `AUTO_MERGE` stay if they are symbolic refs, and
//!   `sequencer` stays if it is a symbolic link.
//! - `GIT_REFLOG_ACTION` is not read.
//!
//! [`checkout::tree()`]: crate::checkout::tree()

mod error;

use std::path::Path;
use std::sync::atomic::AtomicBool;

use gix::bstr::ByteSlice;

pub use error::Error;

use crate::checkout::{self, engine};
use crate::git_config::{entries, git_bool};
use crate::head_update::{self, HeadUpdate, LockError, ResetError};
use crate::lookup;
use crate::{hooks, index};

/// What to reset to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Target {
    /// The commit of `HEAD`, or an empty tree if `HEAD` is unborn.
    Head,
    /// This commit, or the one that this tag leads to.
    Commit(gix::ObjectId),
}

impl From<gix::ObjectId> for Target {
    fn from(id: gix::ObjectId) -> Self {
        Target::Commit(id)
    }
}

impl From<gix::Id<'_>> for Target {
    fn from(id: gix::Id<'_>) -> Self {
        Target::Commit(id.detach())
    }
}

/// The result of a reset.
#[derive(Debug)]
#[non_exhaustive]
pub struct Outcome {
    /// The value that `HEAD` had, or `None` if it was unborn.
    pub old: Option<gix::ObjectId>,
    /// The commit it has now, or `None` if it is still unborn.
    pub new: Option<gix::ObjectId>,
    /// What the checkout of [`hard()`] did.
    pub checkout: Option<checkout::Outcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Soft,
    Mixed,
    Hard,
}

/// Prepare moving `HEAD` to `target`, with the index and the worktree as they are.
pub fn soft(repo: &gix::Repository, target: impl Into<Target>) -> Prepare<'_> {
    Prepare::new(repo, target.into(), Kind::Soft)
}

/// Prepare moving `HEAD` and resetting the index to `target`, with the worktree as it is.
pub fn mixed(repo: &gix::Repository, target: impl Into<Target>) -> Prepare<'_> {
    Prepare::new(repo, target.into(), Kind::Mixed)
}

/// Prepare moving `HEAD` and resetting the index and the worktree to `target`. Changes to tracked
/// files are lost, as are files in the way of those of `target`.
pub fn hard(repo: &gix::Repository, target: impl Into<Target>) -> Prepare<'_> {
    Prepare::new(repo, target.into(), Kind::Hard)
}

/// A reset that is being configured. Run it with [`Prepare::execute()`].
pub struct Prepare<'repo> {
    repo: &'repo gix::Repository,
    target: Target,
    kind: Kind,
    skip_hooks: bool,
    run_filters: bool,
}

impl<'repo> Prepare<'repo> {
    fn new(repo: &'repo gix::Repository, target: Target, kind: Kind) -> Self {
        Prepare {
            repo,
            target,
            kind,
            skip_hooks: false,
            run_filters: false,
        }
    }

    /// Go on without running the hooks git would run, instead of failing if there are any.
    pub fn skip_hooks(mut self, skip: bool) -> Self {
        self.skip_hooks = skip;
        self
    }

    /// Let [`hard()`] run the filter drivers that the configuration defines, as
    /// [`checkout::Prepare::run_filters()`](crate::checkout::Prepare::run_filters()) does. The
    /// others convert no files.
    pub fn run_filters(mut self, run: bool) -> Self {
        self.run_filters = run;
        self
    }

    /// Run the reset.
    ///
    /// `should_interrupt` stops [`mixed()`] until it writes the index, and [`hard()`] until it
    /// changes the first file.
    pub fn execute(
        self,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Error> {
        let Prepare {
            repo,
            target,
            kind,
            skip_hooks,
            run_filters,
        } = self;
        let repo = &lookup::current(repo);
        check(repo, kind, skip_hooks)?;

        let head = checkout::read_head(repo).map_err(Error::Checkout)?;
        let branch = head_update::branch(&head).map_err(Error::Unsupported)?;
        let commit = match target {
            Target::Head => head.value,
            Target::Commit(id) => Some(id),
        };
        let commit = commit
            .map(|id| checkout::commit_and_tree(repo, id))
            .transpose()
            .map_err(Error::Checkout)?;
        let new = commit.map(|(commit, _)| commit);
        let tree = commit.map_or_else(
            || gix::ObjectId::empty_tree(repo.object_hash()),
            |(_, tree)| tree,
        );
        let message = match target {
            Target::Head => "reset: moving to HEAD".to_owned(),
            Target::Commit(id) => format!("reset: moving to {id}"),
        };
        let update = HeadUpdate::new(repo, &head, branch).map_err(Error::Unsupported)?;
        if new.is_some() {
            update.check_committer().map_err(Error::Unsupported)?;
        }

        let work = || match kind {
            Kind::Soft => Ok(None),
            Kind::Mixed => {
                let target = checkout::index_of_tree(repo, tree).map_err(Error::Checkout)?;
                index::reset(repo, target, progress, should_interrupt).map_err(Error::Index)?;
                Ok(None)
            }
            Kind::Hard => {
                let head_tree = checkout::tree_of_head(repo, &head).map_err(Error::Checkout)?;
                // As git, which finds the name of the branch only for `HEAD`.
                let ref_name = match target {
                    Target::Head => update.branch().map(|name| name.as_bstr()),
                    Target::Commit(_) => None,
                };
                checkout::commit_over(
                    repo,
                    head_tree,
                    tree,
                    (ref_name, new),
                    (checkout::Mode::Force, run_filters),
                    progress,
                    should_interrupt,
                )
                .map(Some)
                .map_err(Error::Checkout)
            }
        };
        let result = update.reset(new, &message, work);
        if matches!(result, Ok(_) | Err(ResetError::NotUpdated { .. })) {
            remove_state(repo.git_dir(), &update);
        }
        let checkout = result.map_err(|err| match err {
            ResetError::Lock(LockError::Ref(err)) => Error::Ref(err),
            ResetError::Lock(LockError::Head(err)) => Error::Checkout(err),
            ResetError::Work(err) => err,
            ResetError::NotUpdated { done, source } => Error::NotUpdated {
                checkout: done,
                source,
            },
        })?;
        Ok(Outcome {
            old: head.value,
            new,
            checkout,
        })
    }
}

/// Refuse what can be refused whatever the target is.
fn check(repo: &gix::Repository, kind: Kind, skip_hooks: bool) -> Result<(), Error> {
    let snapshot = repo.config_snapshot();
    let config = snapshot.plumbing();
    crate::git_config::check_storage(config).map_err(Error::Unsupported)?;
    if kind != Kind::Soft && repo.workdir().is_none() {
        return Err(Error::Checkout(checkout::Error::NoWorktree));
    }
    match kind {
        Kind::Soft => engine::check_permissions_and_format(repo),
        Kind::Mixed | Kind::Hard => engine::check_repository(repo),
    }
    .map_err(unsupported)?;
    check_recurse(config).map_err(Error::Unsupported)?;

    let exists = |name: &str| checkout::exists(&repo.git_dir().join(name)).map_err(Error::Checkout);
    if exists("MERGE_AUTOSTASH")? {
        return Err(Error::Unsupported(
            "MERGE_AUTOSTASH in the git directory, which git turns into a stash entry".into(),
        ));
    }
    if kind == Kind::Soft {
        let index = checkout::read_index(repo).map_err(Error::Checkout)?;
        if exists("MERGE_HEAD")? || index.entries().iter().any(|entry| entry.stage_raw() != 0) {
            return Err(Error::SoftInMerge);
        }
    }
    if !skip_hooks {
        let events: &[&str] = match kind {
            Kind::Soft => &["reference-transaction"],
            Kind::Mixed | Kind::Hard => &["post-index-change", "reference-transaction"],
        };
        hooks::refuse(repo, events).map_err(Error::Unsupported)?;
    }
    Ok(())
}

fn unsupported(err: checkout::Error) -> Error {
    match err {
        checkout::Error::Unsupported(what) => Error::Unsupported(what),
        err => Error::Checkout(err),
    }
}

/// Refuse a `submodule.recurse` that is not a boolean, on which git fails whatever it resets.
fn check_recurse(config: &gix::config::File) -> Result<(), String> {
    for section in config.sections_by_name("submodule").into_iter().flatten() {
        if section.header().subsection_name().is_some() {
            continue;
        }
        for entry in entries(&section)? {
            let value = entry.value.as_ref().map(|value| value.as_bstr());
            if entry.key == "recurse" && git_bool(value).is_none() {
                return Err("a submodule.recurse that is not a boolean, on which git fails".into());
            }
        }
    }
    Ok(())
}

/// Remove the state of an operation in progress, as git's `remove_branch_state` does.
fn remove_state(git_dir: &Path, update: &HeadUpdate<'_>) {
    let picked = update.remove_ref("CHERRY_PICK_HEAD");
    let reverted = update.remove_ref("REVERT_HEAD");
    update.remove_ref("AUTO_MERGE");
    let sequencer = git_dir.join("sequencer");
    if (picked || reverted)
        && std::fs::symlink_metadata(&sequencer).is_ok_and(|metadata| metadata.is_dir())
        && std::fs::read(sequencer.join("todo")).is_ok_and(|todo| is_last_pick(&todo))
    {
        let _ = std::fs::remove_dir_all(&sequencer);
    }
    update.remove_files(&["MERGE_HEAD"]);
    update.remove_files(&checkout::BRANCH_STATE);
}

/// Whether `todo` of the sequencer has one line at most, as git's `have_finished_the_last_pick`
/// finds out: the one of the commit that is being picked.
fn is_last_pick(todo: &[u8]) -> bool {
    todo.find_byte(b'\n')
        .is_none_or(|end| end + 1 == todo.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_pick_is_the_only_line() {
        for (todo, expected) in [
            ("", true),
            ("pick 1 a", true),
            ("pick 1 a\n", true),
            ("pick 1 a\npick 2 b\n", false),
            ("pick 1 a\n\n", false),
        ] {
            assert_eq!(is_last_pick(todo.as_bytes()), expected, "{todo:?}");
        }
    }

    #[test]
    fn every_submodule_recurse_has_to_be_a_boolean() {
        let check = |text: &str| {
            check_recurse(&gix::config::File::try_from(text).expect("valid configuration"))
        };
        assert_eq!(check("[submodule]\n\trecurse\n"), Ok(()));
        assert_eq!(check("[submodule \"a\"]\n\trecurse = bogus\n"), Ok(()));
        assert!(check("[submodule]\n\trecurse = bogus\n\trecurse = true\n").is_err());
    }
}

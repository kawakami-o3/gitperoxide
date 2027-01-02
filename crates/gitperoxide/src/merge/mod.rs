//! Merging a commit into the current branch, where nothing conflicts.
//!
//! [`prepare()`] merges like `git merge --no-edit <theirs>`: `HEAD` is moved forward if it can be,
//! and otherwise a merge commit is made. If the merge conflicts, it fails with
//! [`Error::Conflicts`], which has the paths, and nothing is changed: neither the index nor the
//! files show the conflict, and no merge is in progress.
//!
//! # What is merged
//!
//! - The id of a commit in full.
//! - The name of a ref that leads to a commit: in full (`refs/heads/side`), or short, for which the
//!   first of `refs/<name>`, `refs/tags/<name>`, `refs/heads/<name>`, `refs/remotes/<name>` and
//!   `refs/remotes/<name>/HEAD` is taken.
//!
//! The id of a tag is refused, and that of another object is [`Error::NotACommit`]. Anything else
//! that git reads is [`Error::NotFound`]: expressions such as `side~2`, abbreviated
//! ids, `HEAD`, `@`, `-`, and refs in the git directory such as `FETCH_HEAD` and `ORIG_HEAD` or of
//! other worktrees (`worktrees/<id>/HEAD`), also if there is a branch of that name. Pass the id of
//! the commit instead. The message and the reflog have the name as it was passed.
//!
//! Objects that the repository has only in memory are not found.
//!
//! # What is done
//!
//! - If `HEAD` has the commit already, there is nothing to merge ([`Merge::UpToDate`]).
//! - If the commit has that of `HEAD`, `HEAD` is moved forward to it ([`Merge::FastForward`]),
//!   unless [`Prepare::fast_forward()`] or `merge.ff` says otherwise. An annotated tag that the
//!   repository does not have as `refs/tags/<its name>` gets a merge commit by default, as with
//!   git, since nothing would keep it.
//! - An unborn branch is created at the commit ([`Merge::Initial`]).
//! - Otherwise the trees are merged, and a commit of the result is made, whose parents are `HEAD`
//!   and the commit ([`Merge::Commit`]). Without a common history, this fails with
//!   [`Error::UnrelatedHistories`], unless [`Prepare::allow_unrelated_histories()`] is used.
//!
//! `ORIG_HEAD` is set to the commit of `HEAD`, except for an unborn branch. The files are checked
//! out as [`checkout::switch()`](crate::checkout::switch()) checks them out with
//! [`Mode::Safe`]: changes in the worktree are kept, and refused with
//! [`checkout::Error::LocalChanges`] where they would be lost. For a merge commit, the index must
//! have no changes ([`Error::Staged`]).
//!
//! `HEAD` and the branch are locked before the files are checked out, and the branch is set after
//! it, if both still have the value they had. What an earlier merge left in the git directory
//! (`MERGE_MSG`, `MERGE_MODE`, `MERGE_RR`, `MERGE_LABELS` and `AUTO_MERGE`) is removed at the end.
//!
//! # The merge commit
//!
//! The author and the committer are those that the environment (`GIT_AUTHOR_NAME` and so on) or the
//! configuration gives (`author.*`, `committer.*`, `user.*`). Nothing is made up from the login and
//! host names: without a name or an e-mail address, the merge fails with [`Error::Identity`].
//! `GIT_AUTHOR_DATE` and `GIT_COMMITTER_DATE` are followed in the form `@<seconds> <+hhmm>`, and
//! refused in any other.
//!
//! Without [`Prepare::message()`], the message is that of git, such as `Merge branch 'side' into
//! topic`, with the message of an annotated tag. `merge.suppressDest` and `commit.cleanup` are
//! followed, the latter except for `strip`.
//!
//! # How long it takes
//!
//! Files that one side renamed and the other changed are compared with each other, more often than
//! git does, to find out whether it is certain which file became which. With hundreds of files that
//! were renamed and changed, this takes seconds. Files that were only renamed take almost no time.
//! An interruption is noticed between the steps, but not during any of these: looking for the merge
//! bases, merging the trees, and comparing files.
//!
//! # Refusals
//!
//! Before anything is changed, a merge is refused:
//!
//! - in a bare repository, with an operation in progress (as
//!   [`checkout::Error::OperationInProgress`]), with `MERGE_AUTOSTASH` in the git directory, or
//!   with grafts;
//! - with a `HEAD` that refers to a ref outside `refs/heads/`, or through more than one symbolic
//!   ref;
//! - where the checkout refuses whatever the files are, such as with sparse checkouts;
//! - with `branch.<name>.mergeOptions`, `merge.verifySignatures`, or `pull.twohead` other than
//!   `ort`, and with values of settings on which git's merge fails as it reads them;
//! - with hooks that git would run, unless [`Prepare::skip_hooks()`] is used:
//!   `reference-transaction` always, `post-index-change` if files are checked out, `post-merge`
//!   for a fast-forward and a merge commit, and for the latter `pre-merge-commit`,
//!   `prepare-commit-msg` and `commit-msg`;
//! - with a reflog line to write where the committer is empty or has characters that git removes.
//!
//! A merge that makes a commit is also refused:
//!
//! - with `commit.gpgSign`, unless [`Prepare::skip_signing()`] is used, `merge.log`,
//!   `merge.renormalize`, `commit.cleanup=strip`, `diff.algorithm=patience`,
//!   `diff.default.binary`, or an `i18n.commitEncoding` other than UTF-8;
//! - for a signed tag, which git verifies and writes into the commit, and a message, name or
//!   identity that is not UTF-8;
//! - where a merge driver of the configuration (`merge.<name>.*`) applies to a file whose content
//!   is merged, or where the attribute `merge` differs between the paths of a renamed file;
//! - where changes of both sides overlap in a file, and git may merge its lines in another way:
//!   with the merge driver `union`, if there are several such places, or one that both sides have
//!   some lines of in common, or any with `merge.conflictStyle` set to `diff3` or `zdiff3`; and
//!   with these styles in other files, if the changes have the same result;
//! - where one side removed or renamed a file that the other changed, and both added something at
//!   one path, if one of these styles is set or another driver than `text` is for any of these
//!   paths; and with these styles or `union`, where it is not clear which files are merged;
//! - where a submodule was moved to another commit on both sides;
//! - where git may take other files for renamed than gix, and so merge in another way: if several
//!   removed and added files are similar to each other, if there are more than `merge.renameLimit`
//!   allows, or if a file was renamed to where both sides have the same file;
//! - where one side removed a file, the other replaced it by something of another kind, and both
//!   added something at one path;
//! - with several merge bases that conflict with each other, or that have no common history;
//! - with `merge.directoryRenames=true`, if a file is moved along with a renamed directory, or if
//!   there are several merge bases;
//! - where an attribute file that git and gix read differently may decide how files are merged.
//!
//! Settings that are refused can be changed in memory with
//! [`config_snapshot_mut()`](gix::Repository::config_snapshot_mut).
//!
//! # If it fails on the way
//!
//! Until the trees are merged, a failure changes nothing. After that, objects that nothing refers
//! to may stay, and `ORIG_HEAD` may be set. If the checkout fails as it writes files, those that
//! were written stay, and the index is as before. With [`Error::NotUpdated`], the index and the
//! files are those of the merge, and [`reset::soft()`](crate::reset::soft()) to its commit
//! completes it. [`reset::hard()`](crate::reset::hard()) would also lose local changes that the
//! merge kept.
//!
//! # Differences from git
//!
//! Besides the refusals above and the differences of the
//! [checkout](crate::checkout#differences-from-git):
//!
//! - Conflicts are not written, neither to the index nor to files.
//! - In rare cases, a merge conflicts here and not with git, for example if both sides put the same
//!   submodule at a path where it was moved to and one of them also changed the original.
//! - Ignored files in the way are refused like untracked ones. git overwrites them.
//! - `merge.autoStash` is not followed. Local changes stay as they are, and those that would be
//!   lost are refused.
//! - A revert and a rebase in progress are refused. git merges, and the operation then goes on with
//!   another history.
//! - Where a merge would lose changes to a file marked as assume-unchanged, they are kept and the
//!   merge is refused. git refuses it and loses them.
//! - `ORIG_HEAD` is written once the trees are merged and the refs are locked, so that it stays
//!   where a merge is refused before that. git writes it first.
//! - With an empty message, `HEAD` is moved forward all the same. git then checks out the files and
//!   leaves `HEAD` where it was.
//! - A ref that cannot be read fails the merge. git goes on with the next ref that the name may
//!   stand for.
//! - Characters that git does not take for UTF-8, such as U+FFFE, are written as they are.
//! - `core.maxTreeDepth` is not followed.
//! - Values that git cannot read of settings that every command reads, such as `core.*`, do not
//!   fail the merge.
//! - Only one commit can be merged, always with the strategy `ort` and without its options. There
//!   is nothing like `--squash`, `--no-commit` and `--signoff`.
//! - `GIT_REFLOG_ACTION` and `GIT_MERGE_AUTOEDIT` are not read, and no maintenance is started.

mod error;
pub(crate) mod forward;
mod lines;
mod message;
mod renames;
pub(crate) mod settings;
mod theirs;
mod trees;

use std::sync::atomic::{AtomicBool, Ordering};

use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::objs::Write;

pub use error::Error;

use crate::checkout::{self, MergedError, Mode};
use crate::head_update::{self, HeadUpdate};
use crate::hooks;
use crate::lookup;
use crate::reflog::{self, Ident, IdentityConfig, Role};
use crate::shallow::Boundary;
use forward::Forward;
use settings::ForCommit;
use theirs::Theirs;

/// What was merged.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Merge {
    /// `HEAD` had the commit already, as its own or among those it leads to.
    UpToDate {
        /// The commit of `HEAD`.
        head: ObjectId,
    },
    /// `HEAD` was moved forward.
    FastForward {
        /// The commit `HEAD` had.
        old: ObjectId,
        /// The commit it has now.
        new: ObjectId,
    },
    /// The unborn branch was created.
    Initial {
        /// The commit of the branch.
        new: ObjectId,
    },
    /// A merge commit was made.
    #[non_exhaustive]
    Commit {
        /// The commit `HEAD` had, the first parent.
        old: ObjectId,
        /// The commit that was merged, the second parent.
        theirs: ObjectId,
        /// The merge commit, which `HEAD` has now.
        new: ObjectId,
    },
}

/// Whether to move `HEAD` forward, where that is possible, instead of making a merge commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FastForward {
    /// Move it forward where that is possible (`--ff`).
    Allow,
    /// Always make a merge commit (`--no-ff`), if there is anything to merge.
    Never,
    /// Fail with [`Error::NotFastForward`] where it is not possible (`--ff-only`).
    Only,
}

/// The result of a merge.
#[derive(Debug)]
#[non_exhaustive]
pub struct Outcome {
    /// What was merged.
    pub merge: Merge,
    /// What the checkout did, if the index and the worktree were checked out.
    pub checkout: Option<checkout::Outcome>,
}

/// Prepare merging `theirs`, the name of a ref or the id of a commit, into the current branch of
/// `repo`, or into a detached `HEAD`.
///
/// See the [module documentation](self) for what is accepted, checked and written.
pub fn prepare(repo: &gix::Repository, theirs: impl Into<BString>) -> Prepare<'_> {
    Prepare {
        repo,
        theirs: theirs.into(),
        message: None,
        fast_forward: None,
        allow_unrelated_histories: false,
        skip_signing: false,
        skip_hooks: false,
        run_filters: false,
    }
}

/// A merge that is being configured. Run it with [`Prepare::execute()`].
pub struct Prepare<'repo> {
    repo: &'repo gix::Repository,
    theirs: BString,
    message: Option<String>,
    fast_forward: Option<FastForward>,
    allow_unrelated_histories: bool,
    skip_signing: bool,
    skip_hooks: bool,
    run_filters: bool,
}

impl Prepare<'_> {
    /// Use `message` for the merge commit, if one is made (`-m`). It is cleaned up as
    /// `commit.cleanup` says.
    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// Whether to move `HEAD` forward, whatever `merge.ff` says.
    pub fn fast_forward(mut self, fast_forward: FastForward) -> Self {
        self.fast_forward = Some(fast_forward);
        self
    }

    /// Merge commits that have no history in common, as if an empty tree were their merge base.
    pub fn allow_unrelated_histories(mut self, allow: bool) -> Self {
        self.allow_unrelated_histories = allow;
        self
    }

    /// Make a merge commit without a signature where `commit.gpgSign` asks for one, instead of
    /// failing (`--no-gpg-sign`).
    pub fn skip_signing(mut self, skip: bool) -> Self {
        self.skip_signing = skip;
        self
    }

    /// Go on without running the hooks git would run, instead of failing if there are any.
    pub fn skip_hooks(mut self, skip: bool) -> Self {
        self.skip_hooks = skip;
        self
    }

    /// Run the filter drivers that the configuration defines, as
    /// [`checkout::Prepare::run_filters()`](crate::checkout::Prepare::run_filters()) does.
    pub fn run_filters(mut self, run: bool) -> Self {
        self.run_filters = run;
        self
    }

    /// Merge.
    ///
    /// `should_interrupt` stops the merge until the checkout changes the first file, but not [in
    /// the middle of a long step](self#how-long-it-takes).
    pub fn execute(
        self,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Error> {
        // What is only in memory must not end up in a ref.
        let mut repo = lookup::current(self.repo);
        repo.objects.take_object_memory();
        let repo = &repo;

        let Before {
            mut head,
            head_tree,
            fast_forward,
        } = check(repo)?;
        let fast_forward = self.fast_forward.unwrap_or(fast_forward);
        let theirs = Theirs::find(repo, self.theirs.as_bstr())?;
        let new = theirs.commit;
        let hooks = |events: &[&str]| {
            if self.skip_hooks {
                return Ok(());
            }
            hooks::refuse(repo, events).map_err(Error::Unsupported)
        };
        let forward = |head| Forward {
            repo,
            head,
            head_tree,
            run_filters: self.run_filters,
        };

        let Some(old) = head.value() else {
            if fast_forward == FastForward::Never {
                return Err(Error::Unsupported(
                    "a merge commit on an unborn branch, which has no commit to merge into".into(),
                ));
            }
            hooks(&["reference-transaction", "post-index-change"])?;
            let checkout = forward(&head)
                .initial(new, false, progress, should_interrupt)
                .map_err(|err| from_forward(err, new))?;
            return Ok(Outcome {
                merge: Merge::Initial { new },
                checkout: Some(checkout),
            });
        };

        let boundary = Boundary::read(repo).map_err(Error::Objects)?;
        let bases = trees::bases(repo, &boundary, old, new)?;
        if bases.is_empty() && !self.allow_unrelated_histories {
            return Err(Error::UnrelatedHistories);
        }
        if bases == [new] {
            hooks(&["reference-transaction"])?;
            forward(&head)
                .up_to_date(old)
                .map_err(|err| from_forward(err, old))?;
            return Ok(Outcome {
                merge: Merge::UpToDate { head: old },
                checkout: None,
            });
        }
        let fast_forward = match fast_forward {
            FastForward::Allow if theirs.is_throwaway_tag(repo)? => FastForward::Never,
            other => other,
        };
        if bases == [old] && fast_forward != FastForward::Never {
            hooks(&["reference-transaction", "post-index-change", "post-merge"])?;
            let message = action(
                &theirs,
                if self.message.is_some() {
                    "Fast-forward (no commit created; -m option ignored)"
                } else {
                    "Fast-forward"
                },
            );
            let checkout = forward(&head)
                .fast_forward(old, new, message.as_bstr(), progress, should_interrupt)
                .map_err(|err| from_forward(err, new))?;
            return Ok(Outcome {
                merge: Merge::FastForward { old, new },
                checkout: Some(checkout),
            });
        }
        if fast_forward == FastForward::Only {
            return Err(Error::NotFastForward {
                head: old,
                theirs: new,
            });
        }

        hooks(&[
            "reference-transaction",
            "post-index-change",
            "post-merge",
            "pre-merge-commit",
            "prepare-commit-msg",
            "commit-msg",
        ])?;
        let config = repo.config_snapshot();
        let settings = ForCommit::read(config.plumbing()).map_err(Error::Unsupported)?;
        if settings.sign && !self.skip_signing {
            return Err(Error::Unsupported(
                "commit.gpgSign, which needs gpg to sign the merge commit".into(),
            ));
        }
        if theirs.tag.as_ref().is_some_and(|tag| tag.is_signed()) {
            return Err(Error::Unsupported(
                "a signed tag, which git verifies and writes into the merge commit".into(),
            ));
        }
        let time = reflog::now();
        let header = identities(config.plumbing(), time.as_bstr())?;
        head.set_time(time.as_bstr());
        let message = self.commit_message(&theirs, &head, &settings)?;
        check_staged(repo, head_tree)?;

        let sides = trees::Sides {
            ours: old,
            theirs: new,
            name: theirs.name.as_bstr(),
        };
        let merged = trees::merge(repo, &sides, &settings, &boundary, should_interrupt)?;
        merged.check_files(head_tree)?;
        if should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        let tree = merged.write(repo, should_interrupt)?;
        let mut data = BString::from(format!("tree {tree}\nparent {old}\nparent {new}\n"));
        data.extend_from_slice(&header);
        data.push(b'\n');
        data.extend_from_slice(&message);
        let commit = repo
            .objects
            .write_buf(gix::objs::Kind::Commit, &data)
            .map_err(Error::objects)?;

        let checkout = self.move_to(
            repo,
            &head,
            (old, head_tree),
            (commit, tree),
            action(&theirs, "Merge made by the 'ort' strategy.").as_bstr(),
            progress,
            should_interrupt,
        )?;
        Ok(Outcome {
            merge: Merge::Commit {
                old,
                theirs: new,
                new: commit,
            },
            checkout: Some(checkout),
        })
    }

    /// Check out the merge commit, and move the branch to it.
    #[expect(clippy::too_many_arguments)]
    fn move_to(
        &self,
        repo: &gix::Repository,
        head: &HeadUpdate<'_>,
        (old, head_tree): (ObjectId, ObjectId),
        (commit, tree): (ObjectId, ObjectId),
        message: &BStr,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<checkout::Outcome, Error> {
        let locked = head
            .lock(Some(commit))
            .map_err(|err| from_forward(err.into(), commit))?;
        // Another merge may have begun while the trees were merged.
        checkout::check_operations(repo.git_dir())?;
        let lines = head.lines(commit, message).map_err(Error::Ref)?;
        head.write_orig_head(old, forward::ORIG_HEAD_MESSAGE)
            .map_err(Error::OrigHead)?;
        let outcome = checkout::merged(
            repo,
            head_tree,
            tree,
            self.run_filters,
            progress,
            should_interrupt,
        )
        .map_err(|err| match err {
            MergedError::Staged(paths) => Error::Staged { paths },
            MergedError::Checkout(err) => err.into(),
        })?;
        let outcome = forward::updated(outcome, || {
            lines.append()?;
            locked.commit()
        })
        .map_err(|err| from_forward(err, commit))?;
        forward::remove_state(head);
        Ok(outcome)
    }

    /// The message of the merge commit, cleaned up.
    fn commit_message(
        &self,
        theirs: &Theirs,
        head: &HeadUpdate<'_>,
        settings: &ForCommit,
    ) -> Result<BString, Error> {
        let message = match &self.message {
            Some(message) => message.as_str().into(),
            None => message::default(
                theirs,
                head.branch().map_or("HEAD".into(), short_name),
                &settings.suppress_dest,
            ),
        };
        let message = message::clean_up(message.as_bstr(), settings.cleanup);
        if message.is_empty() {
            return Err(Error::EmptyMessage);
        }
        if message.contains(&0) {
            return Err(Error::Unsupported("a message with a NUL".into()));
        }
        if message.to_str().is_err() {
            return Err(Error::Unsupported("a message that is not UTF-8".into()));
        }
        Ok(message)
    }
}

/// What is known before looking at what is merged.
struct Before<'repo> {
    head: HeadUpdate<'repo>,
    head_tree: ObjectId,
    /// `merge.ff`.
    fast_forward: FastForward,
}

/// Refuse what can be refused whatever is merged.
fn check(repo: &gix::Repository) -> Result<Before<'_>, Error> {
    let snapshot = repo.config_snapshot();
    let config = snapshot.plumbing();
    crate::git_config::check_storage(config).map_err(Error::Unsupported)?;
    if repo.workdir().is_none() {
        return Err(checkout::Error::NoWorktree.into());
    }
    let git_dir = repo.git_dir();
    checkout::check_operations(git_dir)?;
    if checkout::exists(&git_dir.join("MERGE_AUTOSTASH"))? {
        return Err(Error::Unsupported(
            "MERGE_AUTOSTASH in the git directory, which git applies to the worktree".into(),
        ));
    }
    let head = checkout::read_head(repo)?;
    let branch = head_update::branch(&head).map_err(Error::Unsupported)?;
    settings::check(config, branch.as_ref().map(short_name), &["ort"])
        .map_err(Error::Unsupported)?;
    let fast_forward = settings::fast_forward(config).map_err(Error::Unsupported)?;
    crate::grafts::check(repo).map_err(Error::Unsupported)?;

    let head_tree = checkout::tree_of_head(repo, &head)?;
    checkout::check_before(repo, head_tree, Mode::Safe)?;
    let head = HeadUpdate::new(repo, &head, branch).map_err(Error::Unsupported)?;
    head.check_committer().map_err(Error::Unsupported)?;
    Ok(Before {
        head,
        head_tree,
        fast_forward,
    })
}

/// The name of a branch without `refs/heads/`.
fn short_name(branch: &gix::refs::FullName) -> &BStr {
    let name = branch.as_bstr();
    name.strip_prefix(b"refs/heads/").unwrap_or(name).as_bstr()
}

/// The reflog message `merge <theirs>: <what>`.
fn action(theirs: &Theirs, what: &str) -> BString {
    let mut message = BString::from("merge ");
    message.extend_from_slice(&theirs.name);
    message.extend_from_slice(b": ");
    message.extend_from_slice(what.as_bytes());
    message
}

/// The lines of the author and the committer in the commit.
fn identities(config: &gix::config::File, time: &BStr) -> Result<BString, Error> {
    let identity = IdentityConfig::from_config(config).map_err(Error::Unsupported)?;
    let mut lines = BString::default();
    for (role, key) in [(Role::Author, "author "), (Role::Committer, "committer ")] {
        let ident = Ident::given(role, &identity, time).map_err(Error::Identity)?;
        lines.extend_from_slice(key.as_bytes());
        lines.extend_from_slice(&ident.signature());
        lines.push(b'\n');
    }
    Ok(lines)
}

/// Fail if the index has other entries than `head_tree`, before the work of merging. The checkout
/// looks again once the index is locked.
fn check_staged(repo: &gix::Repository, head_tree: ObjectId) -> Result<(), Error> {
    let index = checkout::read_index(repo)?;
    let head = repo.index_from_tree(&head_tree).map_err(Error::objects)?;
    let paths = checkout::staged(&index, &head);
    if paths.is_empty() {
        Ok(())
    } else {
        Err(Error::Staged { paths })
    }
}

/// The error of moving `HEAD` to `new`.
fn from_forward(err: forward::Error, new: ObjectId) -> Error {
    match err {
        forward::Error::Checkout(err) => err.into(),
        forward::Error::OrigHead(err) => Error::OrigHead(err),
        forward::Error::Ref(err) => Error::Ref(err),
        forward::Error::NotUpdated { checkout, source } => Error::NotUpdated {
            new,
            checkout,
            source,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of its own for a test, which is removed with it.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let unique = format!("gitperoxide-merge-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(unique);
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir(&path).expect("create a directory");
            Scratch(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Move `main` to a new commit, where `change` changes the repository before the locks are
    /// taken. Nothing may move then.
    fn move_after(name: &str, change: impl FnOnce(&gix::Repository)) -> Error {
        let scratch = Scratch::new(name);
        gix::init(&scratch.0).expect("a repository");
        let git_dir = scratch.0.join(".git");
        let config = git_dir.join("config");
        let mut text = std::fs::read_to_string(&config).expect("the configuration");
        text += "[user]\nname = N\nemail = e@example.com\n";
        std::fs::write(&config, text).expect("write the configuration");
        let repo = gix::open_opts(&scratch.0, gix::open::Options::isolated()).expect("open");

        let tree = repo.empty_tree().id;
        repo.objects
            .write_buf(gix::objs::Kind::Tree, b"")
            .expect("write the tree");
        let commit = |message: &str| {
            let who = "N <e@example.com> 1 +0000";
            let text = format!("tree {tree}\nauthor {who}\ncommitter {who}\n\n{message}\n");
            repo.objects
                .write_buf(gix::objs::Kind::Commit, text.as_bytes())
                .expect("write a commit")
        };
        let (old, new) = (commit("old"), commit("new"));
        let heads = git_dir.join("refs/heads");
        for branch in ["main", "twin"] {
            std::fs::write(heads.join(branch), format!("{old}\n")).expect("write a ref");
        }
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").expect("write HEAD");

        let Ok(Before { head, .. }) = check(&repo) else {
            panic!("the repository is refused");
        };
        change(&repo);
        let err = prepare(&repo, "side")
            .move_to(
                &repo,
                &head,
                (old, tree),
                (new, tree),
                "merge".into(),
                &mut gix::progress::Discard,
                &AtomicBool::new(false),
            )
            .expect_err("the change is noticed");
        for branch in ["main", "twin"] {
            let value = std::fs::read_to_string(heads.join(branch)).expect("read a ref");
            assert_eq!(value, format!("{old}\n"), "{branch}");
        }
        err
    }

    #[test]
    fn a_switch_before_the_locks_is_noticed() {
        let err = move_after("switch", |repo| {
            std::fs::write(repo.git_dir().join("HEAD"), "ref: refs/heads/twin\n").expect("write");
        });
        assert!(matches!(err, Error::Ref(_)), "{err:?}");
    }

    #[test]
    fn a_merge_that_began_before_the_locks_is_noticed() {
        let err = move_after("operation", |repo| {
            std::fs::write(repo.git_dir().join("MERGE_HEAD"), "").expect("write");
        });
        assert!(
            matches!(
                err,
                Error::Checkout(checkout::Error::OperationInProgress(_))
            ),
            "{err:?}"
        );
    }

    #[test]
    fn changes_staged_before_the_locks_are_noticed() {
        let err = move_after("staged", |repo| {
            let mut state = gix::index::State::new(repo.object_hash());
            state.dangerously_push_entry(
                Default::default(),
                repo.empty_blob().id,
                gix::index::entry::Flags::empty(),
                gix::index::entry::Mode::FILE,
                "new".into(),
            );
            gix::index::File::from_state(state, repo.index_path())
                .write(Default::default(), Default::default(), None)
                .expect("write the index");
        });
        match err {
            Error::Staged { paths } => assert_eq!(paths, ["new"]),
            other => panic!("{other:?}"),
        }
    }
}

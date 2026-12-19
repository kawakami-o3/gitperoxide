//! Pulling with fast-forwards only.
//!
//! [`fast_forward()`] fetches the upstream of the current branch and moves the branch, the index
//! and the worktree forward to it, like `git pull --ff-only` without arguments
//! ([`Mode::Safe`]). With [`Mode::Force`], local changes are discarded instead, like `git fetch`
//! followed by `git reset --hard` to the commit that Safe would move to.
//!
//! # What is fetched and merged
//!
//! The remote is `branch.<name>.remote` of the current branch. Without it, it is the only
//! remote if there is one, and `origin` otherwise, as with git. It is fetched as
//! [`fetch::prepare()`] fetches it, which marks in `FETCH_HEAD` what is
//! to be merged as git does: the refs that `branch.<name>.merge` names, also those that no
//! refspec stores; without it, the first ref of the first refspec if that is no pattern; and the
//! remote's `HEAD` if there are no refspecs either.
//!
//! Exactly one ref must be marked: none fails with [`Error::NoMergeCandidates`], more than one
//! with [`Error::MultipleMergeHeads`]. Its commit (through tags) is merged:
//!
//! - If `HEAD` already has it, or `HEAD` is unborn and has nothing, there is nothing to merge
//!   ([`Merge::UpToDate`]) or the branch is created ([`Merge::Initial`]).
//! - If it has `HEAD`'s commit, `HEAD` is moved forward to it ([`Merge::FastForward`]). A detached
//!   `HEAD` is moved too, which happens where the first fetch refspec is no pattern, as after a
//!   clone of a single branch, as with git.
//! - Otherwise the histories diverged, and the pull fails with [`Error::NotFastForward`], also
//!   with [`Mode::Force`], which never moves to another history: that would lose the local
//!   commits.
//!
//! # What is written
//!
//! The fetch writes what a fetch writes, and the reflog lines of the refs it updates start with
//! `pull --ff-only:` with [`Mode::Safe`], as git's do there, and with `fetch:` with
//! [`Mode::Force`]. Then, with [`Mode::Safe`]:
//!
//! - `ORIG_HEAD` is set to `HEAD`'s commit, whether there is anything to merge or not, and before
//!   the checkout, so that it is written also where the checkout refuses, as with git. An unborn
//!   `HEAD` writes no `ORIG_HEAD`.
//! - The tree of the merged commit is checked out over that of `HEAD`, as
//!   [`checkout::switch()`](crate::checkout::switch()) checks it out with [`Mode::Safe`]: local
//!   changes are kept where they do not conflict, and the pull is refused with
//!   [`checkout::Error::LocalChanges`] where they would be
//!   lost.
//! - The branch (or a detached `HEAD`) is moved, with the reflog line `pull --ff-only:
//!   Fast-forward` for it and for `HEAD`, or `initial pull` for an unborn branch.
//! - `MERGE_MSG`, `MERGE_MODE` and `MERGE_RR` are removed, except for an unborn branch.
//!
//! With [`Mode::Force`], the tree of the commit is checked out over that of `HEAD` with
//! [`Mode::Force`], also where there is nothing to merge, which then resets the index and the
//! worktree to `HEAD`. Then `ORIG_HEAD` is set to `HEAD`'s commit (or removed if `HEAD` is
//! unborn), the branch is moved with the reflog line `reset: moving to <id>`, and
//! `MERGE_MSG`, `MERGE_MODE`, `MERGE_RR` and `SQUASH_MSG` are removed, as `git reset --hard <id>`
//! does. Where the commit is `HEAD`'s already, the branch is not written, and the line is added to
//! the reflog of `HEAD` alone, also as with git.
//!
//! The ref to move is locked before the checkout and set after it, if it still has the value it
//! had. A reflog line of `ORIG_HEAD` is written where `core.logAllRefUpdates=always` says so or
//! its reflog exists, and only if its value changes.
//!
//! # Refusals before the fetch
//!
//! These fail before anything is fetched or changed:
//!
//! - a bare repository, an operation in progress (as
//!   [`checkout::Error::OperationInProgress`]), and
//!   `AUTO_MERGE` or `MERGE_AUTOSTASH` in the git directory;
//! - a `HEAD` that refers to a ref outside `refs/heads/`, or through more than one symbolic ref;
//! - what the checkout refuses whatever the merged commit is, such as sparse checkouts, and
//!   with [`Mode::Safe`] unmerged entries in the index;
//! - with [`Mode::Safe`] and a `HEAD` that is not unborn, `merge.verifySignatures` (which needs
//!   gpg), `branch.<name>.mergeOptions` (whose options change what the merge does) and a
//!   `pull.twohead` strategy that git does not have built in (for which git looks for a
//!   program);
//! - values of settings that git fails on as it reads them: those that `git pull` reads and, for
//!   a `HEAD` that is not unborn, those that `git merge` reads, with [`Mode::Safe`];
//!   `submodule.recurse` with [`Mode::Force`]. Color settings and the settings that every git
//!   command reads (`git_default_config`, such as `core.*` and `push.default`) are not checked;
//! - hooks that git would run (`post-index-change`, and `post-merge` with [`Mode::Safe`]), unless
//!   [`Prepare::skip_hooks()`] is used, as well as the `reference-transaction` hook of the fetch;
//! - a reflog line to write where the configured committer is empty or has characters that git
//!   removes;
//! - a remote that `branch.<name>.remote` names as `.`, a URL, or a name the configuration does
//!   not have, as the fetch only fetches from configured remotes;
//! - a fetch refspec that may store the current branch.
//!
//! Where no remote can be chosen, `FETCH_HEAD` is emptied and the pull fails with
//! [`Error::NoMergeCandidates`], as with git: [`NoMergeReason::Detached`] for a detached `HEAD`,
//! and [`NoMergeReason::NoUpstream`] otherwise.
//!
//! # Differences from git
//!
//! Besides those of [`fetch`](crate::fetch#differences-from-git) and of the checkout:
//!
//! - With [`Mode::Safe`], ignored files in the way are refused like untracked ones, as by the
//!   checkout. git overwrites them where it fast-forwards.
//! - Refusals before the fetch that git makes only after it, or not at all, leave `FETCH_HEAD`
//!   and the remote-tracking refs as they were: an operation in progress other than a merge,
//!   `AUTO_MERGE` and `MERGE_AUTOSTASH`, hooks, the settings of `git merge` (unreadable values,
//!   `merge.verifySignatures`, `branch.<name>.mergeOptions`, `pull.twohead`), a refspec to the
//!   current branch, sparse checkouts, gitlinks with `submodule.recurse`, and a committer that
//!   git would not write.
//! - A `branch.<name>.remote` of `.`, a URL or a name without configuration is refused. git
//!   fetches from it.
//! - A fetch refspec that stores a branch checked out in another worktree fails the fetch, as
//!   [`fetch::Error::CheckedOut`], in both modes. git's pull updates that branch, and leaves the
//!   index and the files of the other worktree as they were.
//! - Values that git cannot read of color settings and of the settings that every git command
//!   reads, such as `push.default=bogus`, do not fail the pull, as they do with git.
//! - `pull.rebase` and `branch.<name>.rebase` are not followed: git refuses any local change with
//!   them, even with `--ff-only`, which local changes do not need, as they are kept or refused
//!   by the checkout.
//! - `pull.autoStash` and `merge.autoStash` (and `rebase.autoStash` with `pull.rebase`) are not
//!   followed. Where git fast-forwards with them, it stashes every local change and applies the
//!   stash again afterwards, which leaves staged changes to tracked files unstaged. Here local
//!   changes stay as they are, staged or not, and those that would be lost are refused.
//! - A `diff.orderFile` that starts with `~<user>` for a user that git cannot find fails git's
//!   merge, which reads it as a path. It is not checked here, as it does not change what a
//!   fast-forward writes.
//! - A `[remote ""]` section with keys, which git counts as remotes called after the keys, does
//!   not count when the remote is chosen: with one other remote and no `branch.<name>.remote`,
//!   that remote is fetched from, where git looks for `origin`.
//! - `pull.twohead=ours` or `subtree` does not make a merge commit, as git's does despite
//!   `--ff-only`.
//! - `fetch.all` is not followed: only the remote of the upstream is fetched, which has what is
//!   merged.
//! - For an unborn branch whose upstream is an annotated tag, the branch is set to its commit.
//!   git fails there after writing the index and the worktree.
//! - `GIT_REFLOG_ACTION` is not read, no maintenance is started, and submodules are neither
//!   fetched nor updated.
//! - With [`Mode::Force`], diverged histories are refused, an operation in progress is refused,
//!   and the refusals before the fetch apply too.

mod error;
mod settings;

use std::path::Path;
use std::sync::atomic::AtomicBool;

use gix::bstr::{BStr, BString, ByteSlice};
use gix::refs::transaction::PreviousValue;
use gix::refs::{FullName, Target};

pub use crate::checkout::Mode;
pub use crate::connection::ConfigureClientFn;
pub use error::{Error, NoMergeReason};

use crate::checkout;
use crate::connection::Credentials;
use crate::fetch;
use crate::hooks;
use crate::ref_update::{BoxError, Writer, check_name_conflicts, is_ancestor};
use crate::remote_config::{Remote, Remotes};

/// The reflog action of a pull with fast-forwards only, as git names it.
const ACTION: &str = "pull --ff-only";

/// What was merged.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Merge {
    /// `HEAD` had the fetched commit already, as its own or among those it leads to.
    UpToDate {
        /// The commit of `HEAD`.
        head: gix::ObjectId,
    },
    /// `HEAD` was moved forward.
    FastForward {
        /// The commit `HEAD` had.
        old: gix::ObjectId,
        /// The commit it has now.
        new: gix::ObjectId,
    },
    /// The unborn branch was created.
    Initial {
        /// The commit of the branch.
        new: gix::ObjectId,
    },
}

/// The result of a pull.
#[derive(Debug)]
#[non_exhaustive]
pub struct Outcome {
    /// What the fetch did.
    pub fetch: fetch::Outcome,
    /// What was merged.
    pub merge: Merge,
    /// What the checkout did, if the index and the worktree were checked out.
    pub checkout: Option<checkout::Outcome>,
}

/// Prepare pulling the upstream of the current branch of `repo` into it with fast-forwards only.
///
/// See the [module documentation](self) for what is fetched, checked and written.
pub fn fast_forward(repo: &gix::Repository, mode: Mode) -> Prepare<'_> {
    Prepare {
        repo,
        mode,
        credentials: Credentials::None,
        configure_client: None,
        skip_hooks: false,
        run_filters: false,
    }
}

/// A pull that is being configured. Run it with [`Prepare::execute()`].
pub struct Prepare<'repo> {
    repo: &'repo gix::Repository,
    mode: Mode,
    credentials: Credentials,
    configure_client: Option<Box<ConfigureClientFn>>,
    skip_hooks: bool,
    run_filters: bool,
}

impl Prepare<'_> {
    /// Use `authenticate` to obtain credentials, as
    /// [`fetch::Prepare::with_credentials()`](crate::fetch::Prepare::with_credentials()) does.
    pub fn with_credentials(mut self, authenticate: gix::remote::AuthenticateFn<'static>) -> Self {
        self.credentials = Credentials::Callback(authenticate);
        self
    }

    /// Obtain credentials from the configured credential helpers, as
    /// [`fetch::Prepare::with_credential_helpers()`]
    /// does.
    pub fn with_credential_helpers(mut self) -> Self {
        self.credentials = Credentials::Helpers;
        self
    }

    /// Adjust the HTTP client before it is built, as
    /// [`fetch::Prepare::with_http_client()`](crate::fetch::Prepare::with_http_client()) does.
    pub fn with_http_client(mut self, configure: Box<ConfigureClientFn>) -> Self {
        self.configure_client = Some(configure);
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

    /// Fetch and merge.
    ///
    /// `should_interrupt` stops the fetch, and the checkout until it changes the first file.
    pub fn execute(
        self,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Error> {
        let Prepare {
            repo,
            mode,
            credentials,
            configure_client,
            skip_hooks,
            run_filters,
        } = self;
        let before = check(repo, mode, skip_hooks)?;

        let fetch_head = repo.git_dir().join("FETCH_HEAD");
        let Some(remote) = before.remote.as_ref() else {
            // As git, which fetches from no remote and empties `FETCH_HEAD`.
            std::fs::write(&fetch_head, b"")
                .map_err(|err| Error::Fetch(fetch::Error::FetchHead(err)))?;
            return Err(Error::NoMergeCandidates(before.no_merge_reason(None)));
        };
        let mut fetch = fetch::prepare(repo, remote.name.as_bstr())
            .skip_hooks(skip_hooks)
            .reflog_action(match mode {
                Mode::Safe => ACTION,
                Mode::Force => "fetch",
            });
        fetch = match credentials {
            Credentials::None => fetch,
            Credentials::Callback(authenticate) => fetch.with_credentials(authenticate),
            Credentials::Helpers => fetch.with_credential_helpers(),
        };
        if let Some(configure) = configure_client {
            fetch = fetch.with_http_client(configure);
        }
        let fetched = fetch
            .execute(progress, should_interrupt)
            .map_err(Error::Fetch)?;
        if !fetched.is_complete() {
            return Err(Error::FetchIncomplete(Box::new(fetched)));
        }

        let heads: Vec<&fetch::RefOutcome> = fetched.refs.iter().filter(|r| r.for_merge).collect();
        let merged = match heads.as_slice() {
            [] => {
                let upstream = before.merge.first().cloned();
                return Err(Error::NoMergeCandidates(before.no_merge_reason(upstream)));
            }
            [head] => fetch::connected::commit(repo, head.new).ok_or_else(|| {
                Error::Objects(format!("{} does not lead to a commit", head.new).into())
            })?,
            heads => {
                return Err(Error::MultipleMergeHeads(
                    heads.iter().map(|head| head.remote_ref.clone()).collect(),
                ));
            }
        };

        let merger = Merger {
            repo,
            mode,
            run_filters,
            writer: before.writer,
            branch: before.branch,
            head_raw: before.head_raw,
            head_tree: before.head_tree,
        };
        let (merge, checkout) = match before.head {
            None => merger.initial(merged, progress, should_interrupt)?,
            Some(head) => {
                if head == merged || is_ancestor(repo, merged, head).map_err(Error::Objects)? {
                    merger.up_to_date(head, progress, should_interrupt)?
                } else if is_ancestor(repo, head, merged).map_err(Error::Objects)? {
                    merger.fast_forward(head, merged, progress, should_interrupt)?
                } else {
                    return Err(Error::NotFastForward {
                        head,
                        fetched: merged,
                    });
                }
            }
        };
        Ok(Outcome {
            fetch: fetched,
            merge,
            checkout,
        })
    }
}

/// What is known before the fetch.
struct Before<'repo> {
    writer: Writer<'repo>,
    /// The branch `HEAD` refers to; `None` if it is detached.
    branch: Option<FullName>,
    /// The commit of `HEAD`; `None` if it is unborn.
    head: Option<gix::ObjectId>,
    /// The content of `HEAD`.
    head_raw: Target,
    head_tree: gix::ObjectId,
    /// The remote to fetch from, if there is one.
    remote: Option<Remote>,
    /// `branch.<name>.merge` of the branch.
    merge: Vec<BString>,
}

impl Before<'_> {
    /// Why there is nothing to merge, the way git tells it: a detached `HEAD` first.
    fn no_merge_reason(&self, upstream: Option<BString>) -> NoMergeReason {
        if self.branch.is_none() {
            NoMergeReason::Detached
        } else if let Some(upstream) = upstream {
            NoMergeReason::UpstreamNotFetched(upstream)
        } else {
            NoMergeReason::NoUpstream
        }
    }
}

/// Refuse what can be refused before the fetch, and choose the remote.
fn check(repo: &gix::Repository, mode: Mode, skip_hooks: bool) -> Result<Before<'_>, Error> {
    let snapshot = repo.config_snapshot();
    let config = snapshot.plumbing();
    crate::git_config::check_ref_storage(config).map_err(Error::Unsupported)?;
    if repo.workdir().is_none() {
        return Err(Error::Checkout(checkout::Error::NoWorktree));
    }
    let git_dir = repo.git_dir();
    checkout::check_operations(git_dir).map_err(Error::Checkout)?;
    for name in ["AUTO_MERGE", "MERGE_AUTOSTASH"] {
        if checkout::exists(&git_dir.join(name)).map_err(Error::Checkout)? {
            return Err(Error::Unsupported(format!(
                "{name} in the git directory, which git removes or turns into a stash entry as a \
                 ref"
            )));
        }
    }

    let head = checkout::read_head(repo).map_err(Error::Checkout)?;
    let branch = match &head.raw {
        Target::Object(_) => None,
        Target::Symbolic(name) => {
            if head.end.as_ref() != Some(name) {
                return Err(Error::Unsupported(
                    "HEAD refers to a symbolic ref, which git would follow to another branch"
                        .into(),
                ));
            }
            if !name.as_bstr().starts_with(b"refs/heads/") {
                return Err(Error::Unsupported(format!(
                    "HEAD refers to {}, which is not a branch",
                    name.as_bstr()
                )));
            }
            Some(name.clone())
        }
    };
    let short = branch
        .as_ref()
        .map(|name| name.as_bstr()[b"refs/heads/".len()..].as_bstr());
    settings::check(config, mode, short, head.value.is_some())?;

    if !skip_hooks {
        let mut events = vec!["post-index-change"];
        if mode == Mode::Safe && head.value.is_some() {
            events.push("post-merge");
        }
        for event in events {
            if hooks::exists(repo, event).map_err(Error::Unsupported)? {
                return Err(Error::Unsupported(format!(
                    "a {event} hook, which is not run"
                )));
            }
        }
    }

    let head_tree = checkout::tree_of_head(repo, &head).map_err(Error::Checkout)?;
    checkout::check_before(repo, head_tree, mode).map_err(Error::Checkout)?;

    let writer = Writer::new(repo).map_err(Error::Unsupported)?;
    if let Some(reason) = writer.committer_error() {
        let logged = writer.logs("HEAD".into())
            || writer.logs("ORIG_HEAD".into())
            || branch
                .as_ref()
                .is_some_and(|name| writer.logs(name.as_bstr()));
        if logged {
            return Err(Error::Unsupported(reason.to_owned()));
        }
    }

    let remotes = Remotes::from_config(config, repo.object_hash()).map_err(Error::Unsupported)?;
    let configured = short.and_then(|short| remotes.branch(short));
    let remote = match configured.and_then(|branch| branch.remote.as_ref()) {
        Some(name) => match remotes.find(name.as_bstr()) {
            Some(remote) if name != "." => Some(remote.clone()),
            _ => {
                return Err(Error::Unsupported(format!(
                    "branch.{}.remote, which is not the name of a configured remote",
                    short.unwrap_or_default()
                )));
            }
        },
        None => implicit_remote(&remotes),
    };
    if let (Some(remote), Some(branch)) = (&remote, &branch) {
        check_refspecs(remote, branch, repo)?;
    }
    Ok(Before {
        writer,
        branch,
        head: head.value,
        head_raw: head.raw.clone(),
        head_tree,
        remote,
        merge: configured
            .filter(|branch| branch.remote.is_some())
            .map(|branch| branch.merge.clone())
            .unwrap_or_default(),
    })
}

/// The only remote if there is just one, and otherwise `origin` if there is one, as git chooses
/// where nothing names a remote.
fn implicit_remote(remotes: &Remotes) -> Option<Remote> {
    match remotes.all() {
        [only] => Some(only.clone()),
        _ => remotes.find("origin".into()).cloned(),
    }
}

/// Refuse a fetch refspec that may store `branch`, which git's pull fetches into and then
/// checks out, and gitperoxide's fetch refuses to update.
fn check_refspecs(remote: &Remote, branch: &FullName, repo: &gix::Repository) -> Result<(), Error> {
    let ignore_case = repo.config_snapshot().boolean("core.ignoreCase") == Some(true);
    let same = |a: &BStr, b: &BStr| {
        if ignore_case {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    for refspec in remote.fetch.iter().filter(|refspec| !refspec.negative) {
        let stores = if refspec.pattern {
            refspec.source_of(branch.as_bstr()).is_some()
                || (ignore_case
                    && refspec
                        .source_of(branch.as_bstr().to_ascii_lowercase().as_bstr())
                        .is_some())
        } else {
            refspec
                .destination
                .as_ref()
                .filter(|name| !name.is_empty())
                .is_some_and(|name| {
                    same(
                        fetch::map::full_local_name(name.as_bstr()).as_bstr(),
                        branch.as_bstr(),
                    )
                })
        };
        if stores {
            return Err(Error::Unsupported(format!(
                "a fetch refspec of remote.{}.fetch that may store the current branch {}",
                crate::remote_config::shown(remote.name.as_bstr()),
                branch.as_bstr()
            )));
        }
    }
    Ok(())
}

/// Moves `HEAD`, the index and the worktree.
struct Merger<'repo> {
    repo: &'repo gix::Repository,
    mode: Mode,
    run_filters: bool,
    writer: Writer<'repo>,
    branch: Option<FullName>,
    head_raw: Target,
    head_tree: gix::ObjectId,
}

impl Merger<'_> {
    /// Fail if `HEAD` is not what it was, or leads elsewhere, now that the ref to move is
    /// locked.
    fn check_head(&self, value: Option<gix::ObjectId>) -> Result<(), Error> {
        let now = checkout::read_head(self.repo).map_err(Error::Checkout)?;
        if now.raw != self.head_raw || now.value != value {
            return Err(Error::Ref(
                "HEAD changed since it was read, before the ref to move was locked".into(),
            ));
        }
        Ok(())
    }

    /// The ref that moves: the branch, or a detached `HEAD`.
    fn moved(&self) -> FullName {
        self.branch
            .clone()
            .unwrap_or_else(|| FullName::try_from("HEAD").expect("HEAD is a valid ref name"))
    }

    /// The reflogs that a move writes to: that of the ref that moves, and that of `HEAD`.
    fn logs(&self) -> Vec<FullName> {
        let mut logs = vec![self.moved()];
        if self.branch.is_some() {
            logs.push(FullName::try_from("HEAD").expect("HEAD is a valid ref name"));
        }
        logs
    }

    fn checkout(
        &self,
        commit: gix::ObjectId,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<checkout::Outcome, Error> {
        let (commit, tree) =
            checkout::commit_and_tree(self.repo, commit).map_err(Error::Checkout)?;
        checkout::commit_over(
            self.repo,
            self.head_tree,
            (commit, tree),
            (self.mode, self.run_filters),
            progress,
            should_interrupt,
        )
        .map_err(Error::Checkout)
    }

    /// Nothing to merge: with Safe, only `ORIG_HEAD`; with Force, the reset to `HEAD`.
    fn up_to_date(
        self,
        head: gix::ObjectId,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<(Merge, Option<checkout::Outcome>), Error> {
        let merge = Merge::UpToDate { head };
        match self.mode {
            Mode::Safe => {
                self.write_orig_head(head).map_err(Error::OrigHead)?;
                self.remove_state(&["MERGE_MSG", "MERGE_MODE", "MERGE_RR"]);
                Ok((merge, None))
            }
            Mode::Force => {
                // The ref keeps its value, but is locked so that it cannot move while the index and
                // the worktree are reset to it. The lock is released without writing.
                let _locked = self
                    .writer
                    .lock(
                        &self.moved(),
                        Target::Object(head),
                        PreviousValue::MustExistAndMatch(Target::Object(head)),
                    )
                    .map_err(Error::Ref)?;
                self.check_head(Some(head))?;
                let outcome = self.checkout(head, progress, should_interrupt)?;
                let written = self.write_orig_head(head).and_then(|()| {
                    // git does not write a ref whose value stays, but adds the line of `HEAD`.
                    if self.branch.is_some() {
                        self.writer
                            .lines(&["HEAD".into()], (Some(head), head), &reset_message(head))?
                            .append()?;
                    }
                    Ok(())
                });
                if let Err(source) = written {
                    return Err(Error::NotUpdated {
                        checkout: outcome,
                        source,
                    });
                }
                self.remove_state(&checkout::BRANCH_STATE);
                Ok((merge, Some(outcome)))
            }
        }
    }

    /// Move from `head` forward to `merged`.
    fn fast_forward(
        self,
        head: gix::ObjectId,
        merged: gix::ObjectId,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<(Merge, Option<checkout::Outcome>), Error> {
        let moved = self.moved();
        let transaction = self
            .writer
            .lock(
                &moved,
                Target::Object(merged),
                PreviousValue::MustExistAndMatch(Target::Object(head)),
            )
            .map_err(Error::Ref)?;
        self.check_head(Some(head))?;
        let logs = self.logs();
        let logs: Vec<&BStr> = logs.iter().map(FullName::as_bstr).collect();
        let message = match self.mode {
            Mode::Safe => format!("{ACTION}: Fast-forward"),
            Mode::Force => reset_message(merged),
        };
        let lines = self
            .writer
            .lines(&logs, (Some(head), merged), &message)
            .map_err(Error::Ref)?;
        if self.mode == Mode::Safe {
            self.write_orig_head(head).map_err(Error::OrigHead)?;
        }
        let outcome = self.checkout(merged, progress, should_interrupt)?;
        let written = (|| -> Result<(), BoxError> {
            if self.mode == Mode::Force {
                self.write_orig_head(head)?;
            }
            lines.append()?;
            transaction.commit(None)?;
            Ok(())
        })();
        if let Err(source) = written {
            return Err(Error::NotUpdated {
                checkout: outcome,
                source,
            });
        }
        self.remove_state(match self.mode {
            Mode::Safe => &["MERGE_MSG", "MERGE_MODE", "MERGE_RR"][..],
            Mode::Force => &checkout::BRANCH_STATE[..],
        });
        Ok((
            Merge::FastForward {
                old: head,
                new: merged,
            },
            Some(outcome),
        ))
    }

    /// Create the unborn branch at `merged`.
    fn initial(
        self,
        merged: gix::ObjectId,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<(Merge, Option<checkout::Outcome>), Error> {
        let branch = self.moved();
        check_name_conflicts(self.repo, &branch).map_err(Error::Ref)?;
        let transaction = self
            .writer
            .lock(&branch, Target::Object(merged), PreviousValue::MustNotExist)
            .map_err(Error::Ref)?;
        self.check_head(None)?;
        let logs = self.logs();
        let logs: Vec<&BStr> = logs.iter().map(FullName::as_bstr).collect();
        let message = match self.mode {
            Mode::Safe => "initial pull".to_owned(),
            Mode::Force => reset_message(merged),
        };
        let lines = self
            .writer
            .lines(&logs, (None, merged), &message)
            .map_err(Error::Ref)?;
        let outcome = self.checkout(merged, progress, should_interrupt)?;
        let written = (|| -> Result<(), BoxError> {
            if self.mode == Mode::Force {
                self.remove_orig_head()?;
            }
            lines.append()?;
            transaction.commit(None)?;
            Ok(())
        })();
        if let Err(source) = written {
            return Err(Error::NotUpdated {
                checkout: outcome,
                source,
            });
        }
        if self.mode == Mode::Force {
            self.remove_state(&checkout::BRANCH_STATE);
        }
        Ok((Merge::Initial { new: merged }, Some(outcome)))
    }

    /// Set `ORIG_HEAD` to `head`, with a reflog line if its value changes.
    fn write_orig_head(&self, head: gix::ObjectId) -> Result<(), BoxError> {
        let name = FullName::try_from("ORIG_HEAD")?;
        let old = self.orig_head()?;
        let message = match self.mode {
            Mode::Safe => "updating ORIG_HEAD",
            Mode::Force => "reset: updating ORIG_HEAD",
        };
        let lines = if old == Some(head) {
            None
        } else {
            Some(
                self.writer
                    .lines(&["ORIG_HEAD".into()], (old, head), message)?,
            )
        };
        let transaction = self
            .writer
            .lock(&name, Target::Object(head), PreviousValue::Any)?;
        if let Some(lines) = lines {
            lines.append()?;
        }
        transaction.commit(None)?;
        Ok(())
    }

    /// Remove `ORIG_HEAD` and its reflog, if it is there.
    fn remove_orig_head(&self) -> Result<(), BoxError> {
        match self.orig_head()? {
            Some(old) => self
                .writer
                .delete(&[(FullName::try_from("ORIG_HEAD")?, old)], true),
            None => Ok(()),
        }
    }

    /// The value of `ORIG_HEAD`, if it has one.
    fn orig_head(&self) -> Result<Option<gix::ObjectId>, BoxError> {
        Ok(self
            .repo
            .try_find_reference("ORIG_HEAD")?
            .and_then(|reference| reference.target().try_id().map(ToOwned::to_owned)))
    }

    /// Remove these files of the git directory, as git does after a merge or reset. As with git,
    /// which warns, a file that cannot be removed does not fail the pull.
    fn remove_state(&self, names: &[&str]) {
        let git_dir: &Path = self.repo.git_dir();
        for name in names {
            let _ = std::fs::remove_file(git_dir.join(name));
        }
    }
}

/// The reflog message of `git reset --hard <id>`, with the id as given.
fn reset_message(id: gix::ObjectId) -> String {
    format!("reset: moving to {id}")
}

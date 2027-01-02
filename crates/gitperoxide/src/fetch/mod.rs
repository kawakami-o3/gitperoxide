//! Fetching from a remote over HTTP(S) (protocol v0, v1 and v2).
//!
//! [`prepare()`] fetches from a configured remote what its fetch refspecs say, like
//! `git fetch <name>`: it receives missing objects, writes `FETCH_HEAD`, removes refs the remote
//! no longer has if pruning is on, updates refs and their reflogs, and records the branch that the
//! remote's `HEAD` points to as `refs/remotes/<name>/HEAD`. [`Prepare::refspecs()`] chooses what
//! to fetch instead, [`prepare_url()`] fetches from a URL that need not be configured, and
//! [`Prepare::depth()`] limits or extends the history.
//!
//! Refs are only changed after everything they lead to was found to be there. Each is updated on
//! its own: one that cannot be updated is reported in its [`Status`], and the others are updated
//! ([`Outcome::is_complete()`] tells whether all were).
//!
//! # Where a fetch goes
//!
//! To the first `remote.<name>.url`, rewritten by `url.<base>.insteadOf`. The configuration is
//! read as [`push`](crate::push#where-a-push-goes) reads it, with the same three exceptions. Or to
//! the URL given to [`prepare_url()`], rewritten likewise.
//!
//! # Refspecs
//!
//! With [`Prepare::refspecs()`], only what they name is fetched. `remote.<name>.fetch` still says
//! where the remote-tracking refs are: those of what is fetched are updated too. So fetching `main`
//! from `origin` usually updates `refs/remotes/origin/main`. Each place where a ref is stored has a
//! [`RefOutcome`] of its own, so the same [`RefOutcome::remote_ref`] may be there twice. What the
//! caller's refspecs say comes first if both would store something in the same ref.
//!
//! - `FETCH_HEAD` marks all that they name as to be merged, and `branch.<name>.merge` is not used.
//!   The additional update of a remote-tracking ref has no line of its own.
//! - Tags that point to what is fetched follow if one of them has a destination. `tagOpt` counts.
//! - Only refs in their destinations are pruned, so nothing is without destinations. What they or
//!   the settings store is not pruned.
//! - `pruneTags` and `followRemoteHEAD` are not used.
//!
//! If the remote does not have a ref that one of them names, the fetch fails without changing any.
//!
//! There is nothing like the options `--refmap`, `--tags`, `--no-tags`, `--append`, `--atomic` and
//! `--dry-run` of git, and [`pull`](crate::pull) takes no refspecs. The refspec
//! `refs/tags/*:refs/tags/*` fetches all tags, and `remote.<name>.tagOpt` is followed.
//!
//! # Depth
//!
//! With [`Prepare::depth()`], the history of what is fetched ends at a boundary, which makes the
//! repository shallow. The repository has one boundary for all its refs and worktrees, in the file
//! `shallow`, which later fetches keep.
//!
//! - Refs that are not fetched, and local branches, may show less history afterwards too, as far
//!   as they share it with what is fetched.
//! - An update is not a fast-forward if the old value is past the new boundary. So a refspec
//!   without `+` may be rejected, but the boundary stays changed then.
//! - The remote is asked even if all refs have its values already.
//! - Tags that follow are fetched afterwards, without the depth. With [`Depth::Commits`] and
//!   [`Depth::Deepen`], a tag is left out if that would bring history that the depth leaves out,
//!   which git limits for the tag too. That happens for a commit that is there without its
//!   history, such as after an interrupted fetch. A later fetch without a depth gets the tag.
//! - From a remote that is shallow itself, the history ends at its boundary at the latest, also
//!   with [`Depth::Full`]. In a repository that is not shallow, [`Depth::Deepen`] and
//!   [`Depth::Full`] fail then, as a fetch without a depth does.
//! - Shorter history does not free space: the objects stay until git's maintenance removes them.
//! - Open the repository again before you [`push`](crate::push) or walk through history with gix,
//!   which may still go by the boundary from before.
//!
//! There is nothing like the options `--shallow-since`, `--shallow-exclude` and `--update-shallow`
//! of git, and [`clone`](crate::clone) and [`pull`](crate::pull) take no depth.
//!
//! # Settings
//!
//! These are followed: `remote.<name>.fetch`, `tagOpt`, `prune`, `pruneTags` and
//! `followRemoteHEAD`, `fetch.prune`, `fetch.pruneTags`, `fetch.followRemoteHEAD` and
//! `fetch.negotiationAlgorithm`, `feature.experimental` for that, `protocol.version`,
//! `branch.<name>.remote` and `merge` for what `FETCH_HEAD` marks as to be merged, and
//! `core.logAllRefUpdates`, and those of the HTTP client as
//! [`push`](crate::push#settings-of-the-http-client) follows them.
//!
//! A fetch fails with [`Error::Unsupported`], before anything is sent or changed, if
//!
//! - gix does not fully trust the repository, such as one owned by another user that
//!   `safe.directory` does not list, where git refuses to work,
//! - the refs or objects are stored in another format than files (`extensions.refStorage` and
//!   `extensions.objectStorage`, or `GIT_REF_STORAGE_FORMAT`, `GIT_REFERENCE_BACKEND` and
//!   `GIT_OBJECT_STORAGE_FORMAT`), which gix does not read,
//! - an administration file of a worktree cannot be read, or its `HEAD` is a symbolic link or
//!   leads to a ref that only that worktree has,
//! - a setting has a value, or lacks one, on which git fails when it reads it,
//! - `remotes.<name>` makes the name a group of remotes, or `remote.<name>.vcs` names a program,
//! - `transfer.credentialsInUrl` or `protocol.allow` (also per protocol, and
//!   `GIT_ALLOW_PROTOCOL`) forbids the URL,
//! - received objects are to be checked (`fetch.fsckObjects`, `transfer.fsckObjects`),
//! - the repository is a partial clone, or any remote may leave out objects,
//! - `remote.<name>.serverOption` is set, or `core.sharedRepository` gives files other permissions
//!   than the umask,
//! - git would run a `reference-transaction` hook, or whether it would cannot be read from the
//!   settings of hooks, unless [`Prepare::skip_hooks()`] is used. Hooks are looked for as
//!   [`push`](crate::push#where-a-push-goes) does.
//!
//! It fails after the remote's refs were listed, before objects are received, if a reflog line is
//! to be written and the configured committer is empty or has characters that git removes.
//!
//! It fails then too if a depth is given that the remote does not support.
//!
//! The remote being a shallow repository makes it fail too, if that would make the local one
//! shallow and no depth is given.
//!
//! # Differences from git
//!
//! Besides the refusals above, and what [`prepare_url()`] tells about names of remotes, these cases
//! have another result than in git 2.98:
//!
//! - Refs are pruned after objects were received, not before, so that a failed fetch removes
//!   nothing. The branch that `HEAD` of a bare repository points to, and those that worktrees use,
//!   are not pruned. If one ref cannot be removed, the others are. git may remove none.
//! - A tag that pruning removes and the remote still has is fetched again, as by git, but also if
//!   another ref could not be updated. If fetching it fails, it is not removed.
//! - A ref that a refspec stores is not pruned. git may remove a remote-tracking ref that it is
//!   to update, if a refspec of the caller has a destination there.
//! - With pruning, a ref that a refspec with a short source names (`main:refs/remotes/o/main`) is
//!   updated. git removes it first, and then fails to update it.
//! - With refspecs of the caller, a ref that a negative refspec of the settings matches has no
//!   remote-tracking ref, and an object id in the settings is only fetched if it is given too.
//!   git updates the one and fetches the other, against its documentation.
//! - A pattern that stores everything outside `refs/` (`refs/heads/*:x/*`) is an
//!   [`Error::InvalidRefspec`] if the caller gives it. git fetches nothing for it.
//! - Nothing tells that a ref is not stored as the settings say because a refspec of the caller
//!   stores another one there, or because the name it would have is not valid. git warns.
//! - If a refspec stores a ref under the name of a tag that would follow, that tag is not fetched.
//!   git fails if the tag is not there yet.
//! - Two refs that are stored as the same one by way of a symbolic ref are both updated, so the
//!   later one stays.
//! - A ref that is there as a packed ref keeps those below it (`a` and `a/b`) from being stored,
//!   as a loose one does. git fails for both.
//! - An object id in a refspec whose object is there is stored without asking the remote for it.
//!   Over protocol v0 and v1, git fails if another object is missing.
//! - A ref whose file is empty is written again. git fails.
//! - A ref that changed while objects were received is not overwritten, nor is a branch that was
//!   checked out meanwhile.
//! - Where `core.ignoreCase` is set, a ref whose name differs from that of another one only in
//!   case is not stored, as both would be the same file ([`Rejection::CaseConflict`]).
//! - Fetching into a branch that is checked out is also refused if the refspec names a symbolic
//!   ref to it.
//! - Tags that match a negative refspec are never fetched, and not fetched again after pruning
//!   removed them. Only the refspecs of the caller count if there are any. git fetches such tags if
//!   it finds them only after receiving the objects they point to, or after pruning.
//! - `refs/remotes/<name>/HEAD` is also recorded if another ref could not be updated.
//! - A depth applies to all refs that are fetched, and not to tags that follow. If the remote has
//!   new values for some refs, or new tags that follow, git applies it only to those, so the
//!   result depends on what happened on the remote.
//! - A fetch with a depth succeeds if the remote has nothing that the refspecs match. git fails.
//! - If the file `shallow` is a symbolic link, a new boundary takes its place. git writes to what
//!   the link names.
//! - Whether an update is a fast-forward goes by the history after a depth was applied. If that got
//!   longer, git may still go by the one before, so that it rejects an update that it does the next
//!   time.
//! - [`Depth::Full`] is accepted in a repository that is not shallow, where git fails.
//! - If the remote extends the history of a ref that is not fetched, but does not send what that
//!   needs, the fetch is [`Error::Incomplete`]. git leaves a broken repository.
//! - `fetch.showForcedUpdates=false` is not followed. With it, git rewinds refs without `+`.
//! - `http.sslCAInfo` takes the place of the certificates of the system everywhere, as explained
//!   for [`push`](crate::push#differences-from-git).
//! - `http.followRedirects=true` is taken as `initial`: only the first request is redirected, so
//!   that credentials are not sent to another host.
//! - A value of `http.extraHeader` or `credential.username` that is not UTF-8 is an
//!   [`Error::Configure`]. git sends the bytes as they are.
//! - Submodules are not fetched, whatever `fetch.recurseSubmodules` says. Fetch in each.
//! - In a bare repository with `remote.<name>.mirror`, `HEAD` is left as it is.
//! - Reflog messages have `fetch: ` before them, as from `git fetch` without arguments, and
//!   `GIT_REFLOG_ACTION` is not read.
//! - Received objects stay in a pack of their own, whatever `fetch.unpackLimit` says, and no
//!   maintenance is started. Every fetch that receives something adds a pack, so run
//!   `git maintenance` or the like from time to time.
//!
//! If writing a received pack fails at its very end, a `.keep` file may remain in `objects/pack`.

pub(crate) mod connected;
mod error;
mod fetch_head;
pub(crate) mod map;
pub(crate) mod receive;
pub(crate) mod settings;
mod update;

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::refs::FullName;

pub use crate::connection::ConfigureClientFn;
use crate::connection::{self, Connection, Credentials, Purpose, Target, check_object_format};
use crate::hooks;
use crate::http_settings::Context;
use crate::ref_update::{Refs, Writer, without_replacements};
use crate::remote_config::{self, Remote, Remotes};
use crate::shallow::{Boundary, Locked};

pub use error::Error;

use connected::Stop;
use map::{InFetchHead, Mapping, RemoteRef};
use receive::{Keep, Request};
use settings::Settings;
use update::{InUse, RemoteHead, Updater};

/// Why a ref was not updated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rejection {
    /// The update is not a fast-forward and the refspec has no `+`.
    NonFastForward,
    /// The tag exists with another value and the refspec has no `+`.
    TagExists,
    /// The ref is a branch and the new value is not a commit.
    NotACommit,
    /// There is a ref whose name is a directory of this one, or the other way around.
    NameConflict,
    /// There is a ref that the file system does not keep apart from this one, as their names, or
    /// the directories in them, differ only in case.
    CaseConflict,
}

/// What happened to a ref.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Status {
    /// It had the value already.
    UpToDate,
    /// It was created.
    New,
    /// It was updated to a descendant of its old value.
    FastForward,
    /// It was updated to something else.
    Forced,
    /// No refspec stores it. It is only in `FETCH_HEAD`.
    Fetched,
    /// It was not changed.
    Rejected(Rejection),
    /// Receiving or updating it failed.
    Failed(Arc<Error>),
}

/// The result for one ref of the remote, or for one of the places where it is stored.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RefOutcome {
    /// The name of the ref on the remote, or the object id that a refspec names.
    pub remote_ref: BString,
    /// Where it is stored. `None` if it is only in `FETCH_HEAD`.
    pub local_ref: Option<FullName>,
    /// The value that the local ref had before.
    pub old: Option<ObjectId>,
    /// The value on the remote.
    pub new: ObjectId,
    /// Whether `FETCH_HEAD` marks it as to be merged into the current branch. If not, it may have
    /// no line there at all, as explained for [refspecs](self#refspecs).
    pub for_merge: bool,
    /// What happened to the local ref.
    pub status: Status,
}

/// A ref that was to be removed, as the remote no longer has what it was fetched from.
///
/// A tag that the remote has under its own name may be in [`Outcome::refs`] too, if it was fetched
/// again after that.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PrunedRef {
    /// The full name of the local ref.
    pub name: FullName,
    /// Its value.
    pub old: ObjectId,
    /// Why it was not removed.
    pub error: Option<Arc<Error>>,
}

/// The result of a fetch that received everything, except for what [`Status`] says.
#[derive(Clone)]
#[non_exhaustive]
pub struct Outcome {
    /// The URL fetched from, after rewriting.
    pub url: BString,
    /// The refs fetched.
    pub refs: Vec<RefOutcome>,
    /// The refs removed, if pruning is on.
    pub pruned: Vec<PrunedRef>,
    /// The full name of the branch that the remote's `HEAD` points to, as far as the remote told,
    /// which over protocol v2 is asked only for what the refspecs need.
    /// This does not say whether `refs/remotes/<name>/HEAD` was changed.
    pub remote_head: Option<BString>,
}

impl std::fmt::Debug for Outcome {
    /// Shows no user name, password and query of the URL.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Outcome {
            url,
            refs,
            pruned,
            remote_head,
        } = self;
        f.debug_struct("Outcome")
            .field("url", &crate::redact::Url(url.as_ref()))
            .field("refs", refs)
            .field("pruned", pruned)
            .field("remote_head", remote_head)
            .finish()
    }
}

impl Outcome {
    /// Whether every ref has the remote's value, and every one to be pruned is gone.
    pub fn is_complete(&self) -> bool {
        self.refs
            .iter()
            .all(|entry| !matches!(entry.status, Status::Rejected(_) | Status::Failed(_)))
            && self.pruned.iter().all(|entry| entry.error.is_none())
    }
}

/// Start configuring a fetch from the remote called `name` in the configuration of `repo`.
///
/// See the [module documentation](self) for the settings that are read. For a `gix::Remote`, pass
/// its name; changes made to it in memory do not apply.
pub fn prepare<'repo>(repo: &'repo gix::Repository, name: &BStr) -> Prepare<'repo> {
    Prepare::new(repo, Source::Remote(name.to_owned()))
}

/// Start configuring a fetch from `url`, after rewriting, like `git fetch <url>`.
///
/// Without [`Prepare::refspecs()`], the remote's `HEAD` is fetched, which is only recorded in
/// `FETCH_HEAD`. There are two exceptions, as in git: if `branch.<name>.remote` of the current
/// branch is the URL as it is given, what `branch.<name>.merge` says is fetched, and **with
/// `fetch.pruneTags=true`, all tags are fetched and stored instead**, and with `fetch.prune=true`
/// or [`Prepare::prune()`] those that the remote does not have are removed. Give the refspec `HEAD`
/// to fetch only that, whatever the settings say.
///
/// No remote-tracking refs are updated, even if a configured remote has the same URL. If `url` is
/// also the name of a configured remote, git fetches from that remote. Here the fetch is from
/// `url`, and only `remote.<url>.proxy` and `proxyAuthMethod` are followed.
pub fn prepare_url<'repo>(repo: &'repo gix::Repository, url: &BStr) -> Prepare<'repo> {
    Prepare::new(repo, Source::Url(url.to_owned()))
}

/// What the caller asked to fetch from.
pub(crate) enum Source {
    Remote(BString),
    Url(BString),
}

/// How much history a fetch gets, set with [`Prepare::depth()`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Depth {
    /// This many commits of the history of each ref that is fetched, like `git fetch --depth`.
    ///
    /// This also shortens history that is there already, and makes a complete repository shallow.
    Commits(NonZeroU32),
    /// This many commits more, like `git fetch --deepen`.
    ///
    /// The remote does the counting. One with git 2.54 or later counts from the ref with the
    /// shortest history of those that are fetched, and gives **all of them** the depth that
    /// results. If `main` has five commits and `topic` has one, `Deepen` with two leaves three
    /// commits of each, or more where they share history. To have another depth for each, fetch
    /// them one by one with [`Prepare::refspecs()`].
    ///
    /// If the history of none of them ends at the boundary, everything is fetched. In a repository
    /// that is empty or not shallow, this is the same as no depth.
    Deepen(NonZeroU32),
    /// All that the remote has, like `git fetch --unshallow`. In a repository that is not shallow,
    /// this is the same as no depth.
    Full,
}

/// A fetch that is being configured. Run it with [`Prepare::execute()`].
pub struct Prepare<'repo> {
    repo: &'repo gix::Repository,
    from: Source,
    refspecs: Vec<BString>,
    depth: Option<Depth>,
    credentials: Credentials,
    configure_client: Option<Box<ConfigureClientFn>>,
    prune: Option<bool>,
    skip_hooks: bool,
    skip_tls_settings: bool,
    skip_proxy_settings: bool,
    /// What the reflog lines of updated refs start with.
    action: &'static str,
}

impl<'repo> Prepare<'repo> {
    fn new(repo: &'repo gix::Repository, from: Source) -> Prepare<'repo> {
        Prepare {
            repo,
            from,
            refspecs: Vec::new(),
            depth: None,
            credentials: Credentials::None,
            configure_client: None,
            prune: None,
            skip_hooks: false,
            skip_tls_settings: false,
            skip_proxy_settings: false,
            action: "fetch",
        }
    }
}

impl Prepare<'_> {
    /// Fetch what `refspecs` say instead of what the configuration says, like
    /// `git fetch <name> <refspec>...`. See [Refspecs](self#refspecs) for what that changes.
    ///
    /// They are written as for git: `main` names no place to store the branch, so it is recorded in
    /// `FETCH_HEAD` and updates its remote-tracking ref, if the settings have one.
    /// `main:refs/x/main` stores it there too, `+` before it allows updates that are not fast-forwards,
    /// `refs/heads/*:refs/x/*` is for all that match, and `^refs/heads/topic` leaves one out. For
    /// `tag v1` on the command line of git, write `refs/tags/v1:refs/tags/v1`.
    ///
    /// [`Prepare::execute()`] fails with [`Error::InvalidRefspec`], before anything is sent or
    /// changed, if one is not accepted. With no refspecs, the fetch is as without this. The last
    /// call applies.
    pub fn refspecs(mut self, refspecs: impl IntoIterator<Item = impl Into<BString>>) -> Self {
        self.refspecs = refspecs.into_iter().map(Into::into).collect();
        self
    }

    /// Limit or extend the history that is fetched. See [Depth](self#depth). The last call applies.
    pub fn depth(mut self, depth: Depth) -> Self {
        self.depth = Some(depth);
        self
    }

    /// Start the reflog lines of updated refs with `action` instead of `fetch`, as git does where
    /// another command fetches (`GIT_REFLOG_ACTION`). The line of `refs/remotes/<name>/HEAD`
    /// keeps `fetch`, as with git.
    pub(crate) fn reflog_action(mut self, action: &'static str) -> Self {
        self.action = action;
        self
    }

    /// Use `authenticate` to obtain credentials when the remote asks for them.
    ///
    /// This follows the rules of
    /// [`push::Prepare::with_credentials()`](crate::push::Prepare::with_credentials): credentials
    /// are only sent over https, to the host and port of the remote's URL. If a redirect leads
    /// elsewhere and credentials are asked for there, the fetch fails with
    /// [`Error::Authentication`]. To fetch from there, change the remote's URL. As for a push,
    /// the context has the user name of `credential.username` where it applies.
    ///
    /// Without this or [`Prepare::with_credential_helpers()`], no credentials are sent and no
    /// credential helper is run. The last of the two calls applies.
    pub fn with_credentials(mut self, authenticate: gix::remote::AuthenticateFn<'static>) -> Self {
        self.credentials = Credentials::Callback(authenticate);
        self
    }

    /// Obtain credentials from the configured credential helpers (`credential.helper` and
    /// `credential.<url>.*`), selected by git's rules for matching URLs as for
    /// [`push::Prepare::with_credential_helpers()`](crate::push::Prepare::with_credential_helpers),
    /// but without ever prompting the user: if the helpers do
    /// not provide complete credentials, the fetch fails with [`Error::Authentication`].
    pub fn with_credential_helpers(mut self) -> Self {
        self.credentials = Credentials::Helpers;
        self
    }

    /// Adjust the HTTP client before it is built.
    ///
    /// The client starts with reqwest's timeout of 30 seconds without receiving anything.
    /// `configure` can set another one (`builder.timeout(..)`). Use the `reqwest` re-exported as
    /// [`crate::reqwest`].
    ///
    /// # Certificates
    ///
    /// git's settings of TLS (see [Settings of the HTTP
    /// client](crate::push#settings-of-the-http-client)) are applied before `configure`
    /// runs. **Certificates added here add to those of the settings, and nothing here takes those
    /// away**, so an application that decides itself which ones to trust also needs
    /// [`Prepare::skip_tls_settings()`]. So does one that chooses another TLS implementation here,
    /// as a client certificate of the settings does not fit it, and one that gives a configuration
    /// of the implementation, with which reqwest ignores all the settings. Turning the
    /// verification on again (`tls_danger_accept_invalid_certs(false)`) works here, but then the
    /// certificates of the system are trusted, as `http.sslCAInfo` is not read where verification
    /// is off.
    ///
    /// The settings also apply to a proxy over https that is added here: with
    /// `http.sslVerify=false`, **the proxy is not verified either**, and is sent its credentials.
    /// Use [`Prepare::skip_tls_settings()`] with such a proxy.
    ///
    /// # Proxies
    ///
    /// The client already has the proxy of [git's settings](crate::push#proxies). To set one here,
    /// use [`Prepare::skip_proxy_settings()`]: without it, that of the settings comes first.
    ///
    /// Redirects cannot be configured here, since gix sets the redirect policy after `configure`
    /// runs. `http.followRedirects=false` (or `http.<url>.followRedirects=false` for a URL that
    /// matches) turns them off. Headers added here (with
    /// `default_headers`) are also sent after a redirect to another host, so do not put
    /// credentials in them.
    pub fn with_http_client(mut self, configure: Box<ConfigureClientFn>) -> Self {
        self.configure_client = Some(configure);
        self
    }

    /// Neither follow nor refuse the settings of git that say how the remote is verified and how
    /// the client identifies itself: `http.ssl*`, `http.pinnedPubkey` and the variables that take
    /// their place. The client then verifies as reqwest does by default, or as
    /// [`Prepare::with_http_client()`] says.
    ///
    /// Use this where the application decides which certificates to trust, such as only its own.
    /// Without it, those that git's settings name are trusted too, and `http.sslVerify=false` or
    /// `GIT_SSL_NO_VERIFY` turns verification off.
    pub fn skip_tls_settings(mut self, skip: bool) -> Self {
        self.skip_tls_settings = skip;
        self
    }

    /// Neither follow nor refuse git's settings of proxies, except for values on which git fails
    /// as it reads them. Off by default.
    ///
    /// The HTTP client then chooses the proxy by itself: what [`Prepare::with_http_client()`]
    /// sets, or what reqwest finds in variables like `https_proxy` and, with its feature
    /// `system-proxy`, in the settings of the system.
    ///
    /// Settings of TLS that are followed are then refused if any of these variables names a proxy
    /// over https, also if `no_proxy` has the host of the remote, as the client would use them for
    /// the proxy too.
    pub fn skip_proxy_settings(mut self, skip: bool) -> Self {
        self.skip_proxy_settings = skip;
        self
    }

    /// Whether to remove refs that the remote no longer has, whatever `remote.<name>.prune` and
    /// `fetch.prune` say.
    pub fn prune(mut self, prune: bool) -> Self {
        self.prune = Some(prune);
        self
    }

    /// Go on without running the hooks git would run, instead of failing if there are any.
    pub fn skip_hooks(mut self, skip: bool) -> Self {
        self.skip_hooks = skip;
        self
    }

    /// Fetch.
    ///
    /// If this fails, no ref was changed. `FETCH_HEAD` is emptied before connecting, and stays
    /// empty after a failure, so that what an earlier fetch got is not merged by mistake. With
    /// [`Prepare::depth()`], the history may have been limited or extended already.
    pub fn execute(
        self,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Error> {
        let Prepare {
            repo,
            from,
            refspecs,
            depth,
            mut credentials,
            configure_client,
            prune,
            skip_hooks,
            skip_tls_settings,
            skip_proxy_settings,
            action,
        } = self;
        let Plan {
            remote,
            url,
            settings,
            mut updater,
        } = plan(repo, &from, &refspecs, prune, skip_hooks)?;
        let context = Context {
            base: repo.workdir(),
            skip_tls: skip_tls_settings,
            skip_proxy: skip_proxy_settings,
            remote: Some(&remote),
        };
        let target = target(repo, url, &context)?;
        updater.action = action;
        check_interrupt(should_interrupt)?;

        let fetch_head = fetch_head::path(repo);
        std::fs::write(&fetch_head, b"").map_err(Error::FetchHead)?;
        let url = target.written.clone();
        let mut connection = connection::connect(
            Purpose::Fetch,
            settings.version,
            target,
            repo,
            &mut credentials,
            configure_client.map(|configure| Arc::new(Mutex::new(configure))),
            progress,
        )?;
        check_object_format(repo.object_hash(), &connection.handshake.capabilities)?;
        let remote_refs =
            receive::list_refs(&mut connection, map::prefixes(&settings), progress)?.refs;
        check_interrupt(should_interrupt)?;

        // Replacements (`refs/replace/`) count for the fast-forward check, but what is received and
        // checked is what is stored.
        let stored = without_replacements(repo);
        let has_object = |id: &gix::oid| stored.has_object(id);
        let map = map::build(
            &remote_refs,
            &settings,
            &updater.refs,
            repo.object_hash(),
            // A depth is for what was asked for. The remote would count from a tag that follows
            // too, so that a new one on an old commit shortens the history.
            depth.is_none().then_some(&has_object as _),
        )?;
        update::check_not_checked_out(&map, &updater.refs, &updater.in_use)?;
        let remote_head = RemoteHead::new(repo, &remote, &settings, &remote_refs);
        updater.check_committer(&map, &settings, remote_head.as_ref())?;

        // What follows by what is known already. Without a depth, `map` has these.
        let fetched: HashSet<ObjectId> = map.iter().map(|mapping| mapping.id).collect();
        let first_tags: HashSet<BString> = if depth.is_some() && settings.follows_tags() {
            let refs = &updater.refs;
            map::following_tags(
                &remote_refs,
                &settings,
                refs,
                &map,
                &has_object,
                &fetched,
                &[],
            )
            .into_iter()
            .map(|mapping| mapping.remote)
            .collect()
        } else {
            HashSet::new()
        };

        let mut known: HashSet<ObjectId> = updater.refs.ids().collect();
        let mut receiver = Receiver {
            repo: &stored,
            boundary: Boundary::read(repo).map_err(Error::Shallow)?,
            connection,
            remote_refs: &remote_refs,
            settings: &settings,
            progress,
            should_interrupt,
        };
        // Packs are kept until refs point to what is in them.
        let _keep = match depth {
            Some(depth) if !map.is_empty() => {
                receiver.get_to_depth(depth, &map, &known, settings.follows_tags())?
            }
            _ => receiver.get(&map, &known, settings.follows_tags())?,
        };

        // The tags of what was received, which the remote did not send along.
        let mut tags = Vec::new();
        if settings.follows_tags() {
            // A tag that the remote still has is fetched again after pruning removes it.
            let pruned = if settings.prune {
                map::stale(&settings, &updater.refs, &map)
            } else {
                Vec::new()
            };
            tags = map::following_tags(
                &remote_refs,
                &settings,
                &updater.refs,
                &map,
                &has_object,
                &HashSet::new(),
                &pruned,
            );
            // The order in which git writes them to `FETCH_HEAD`.
            tags.sort_by_key(|mapping| !first_tags.contains(&mapping.remote));
        }
        known.extend(fetched);
        let mut left_out = Vec::new();
        let is_limited = match depth {
            Some(Depth::Commits(_)) => true,
            // Without a boundary, this was a fetch without a depth.
            Some(Depth::Deepen(_)) => !receiver.boundary.is_empty(),
            Some(Depth::Full) | None => false,
        };
        if is_limited {
            left_out = receiver.leave_out_incomplete(&mut tags, &mut known)?;
        }
        let (_keep_tags, tags_error) = match receiver.get(&tags, &known, false) {
            Ok(keep) => (keep, None),
            Err(Error::Interrupted) => return Err(Error::Interrupted),
            Err(err) => (Keep::default(), Some(Arc::new(err))),
        };
        updater.boundary = receiver.boundary;
        check_interrupt(should_interrupt)?;

        updater.in_use.refresh(repo, &updater.refs)?;

        let received = map
            .iter()
            .chain(tags.iter().filter(|_| tags_error.is_none()))
            .filter(|mapping| mapping.fetch_head != InFetchHead::No);
        let lines: Vec<fetch_head::Line<'_>> = received
            .map(|mapping| fetch_head::Line {
                id: mapping.id,
                merge: is_merged(repo, mapping),
                remote: mapping.remote.as_bstr(),
            })
            .collect();
        let content = fetch_head::content(&lines, url.as_bstr());
        std::fs::write(&fetch_head, content).map_err(Error::FetchHead)?;

        let pruned = if settings.prune {
            // A tag that could not be fetched again stays.
            let mut kept = map.clone();
            kept.extend(left_out);
            if tags_error.is_some() {
                kept.extend(tags.iter().cloned());
            }
            updater.prune(&settings, &kept)
        } else {
            Vec::new()
        };
        let mappings: Vec<&Mapping> = map.iter().chain(&tags).collect();
        let mut refs: Vec<Option<RefOutcome>> = mappings.iter().map(|_| None).collect();
        for index in updater.order(&mappings) {
            let mapping = mappings[index];
            let (old, status) = match &tags_error {
                Some(err) if index >= map.len() => {
                    let local = mapping.local.as_ref();
                    let old = local.and_then(|name| updater.refs.resolve(name).ok()?.value);
                    (old, Status::Failed(err.clone()))
                }
                _ => updater.update(mapping),
            };
            refs[index] = Some(outcome(repo, mapping, old, status));
        }
        if let Some(head) = &remote_head {
            updater.set_remote_head(head);
        }
        Ok(Outcome {
            url,
            refs: refs.into_iter().flatten().collect(),
            pruned,
            remote_head: map::head_branch(&remote_refs),
        })
    }
}

/// Whether `FETCH_HEAD` marks it as to be merged, which only what leads to a commit can be.
fn is_merged(repo: &gix::Repository, mapping: &Mapping) -> bool {
    mapping.fetch_head == InFetchHead::Merge && connected::commit(repo, mapping.id).is_some()
}

fn outcome(
    repo: &gix::Repository,
    mapping: &Mapping,
    old: Option<ObjectId>,
    status: Status,
) -> RefOutcome {
    RefOutcome {
        remote_ref: mapping.remote.clone(),
        local_ref: mapping.local.clone(),
        old,
        new: mapping.id,
        for_merge: is_merged(repo, mapping),
        status,
    }
}

pub(crate) fn check_interrupt(should_interrupt: &AtomicBool) -> Result<(), Error> {
    if should_interrupt.load(Ordering::Relaxed) {
        return Err(Error::Interrupted);
    }
    Ok(())
}

/// What is known before connecting.
pub(crate) struct Plan<'repo> {
    pub(crate) remote: Remote,
    /// The URL to fetch from, as rewritten.
    pub(crate) url: BString,
    pub(crate) settings: Settings,
    pub(crate) updater: Updater<'repo>,
}

/// Read the configuration and the refs, and fail for everything that can be known before
/// connecting. `refspecs` are those of the caller, if any.
pub(crate) fn plan<'repo>(
    repo: &'repo gix::Repository,
    from: &Source,
    refspecs: &[BString],
    prune: Option<bool>,
    skip_hooks: bool,
) -> Result<Plan<'repo>, Error> {
    let snapshot = repo.config_snapshot();
    let config = snapshot.plumbing();
    connection::check_repository(repo, config)?;
    let remotes = Remotes::from_config(config, repo.object_hash()).map_err(Error::Unsupported)?;
    let remote = match from {
        Source::Remote(name) => {
            let name = name.as_bstr();
            let shown = remote_config::shown(name);
            if remote_config::is_group(config, name).map_err(Error::Unsupported)? {
                return Err(Error::Unsupported(format!(
                    "the group of remotes {shown} (remotes.{shown})"
                )));
            }
            let remote = remotes.find(name).ok_or(Error::RemoteNotFound)?;
            if remote.vcs {
                return Err(Error::Unsupported(format!("remote.{shown}.vcs")));
            }
            remote.clone()
        }
        Source::Url(url) => remotes.of_url(url.as_bstr()),
    };
    let refspecs = settings::given_refspecs(refspecs, repo.object_hash())
        .map_err(|index| Error::InvalidRefspec { index })?;
    let urls = remotes.fetch_urls(&remote);
    remote_config::check_credentials_in_urls(config, &urls).map_err(Error::Unsupported)?;
    let url = urls.into_iter().next().ok_or(Error::NoUrl)?;

    crate::git_config::check_shared_repository(&snapshot).map_err(Error::Unsupported)?;
    if !skip_hooks && hooks::exists(repo, "reference-transaction").map_err(Error::Unsupported)? {
        return Err(Error::Unsupported(
            "a reference-transaction hook, which is not run".into(),
        ));
    }
    let ignore_case = crate::git_config::boolean(config, "core", None, "ignorecase")
        .map_err(Error::Unsupported)?
        .unwrap_or_default();
    let refs = Refs::read(repo, ignore_case).map_err(Error::Objects)?;
    let settings = Settings::read(repo, config, &remotes, &remote, &refs, refspecs, prune)
        .map_err(Error::Unsupported)?;
    let in_use = InUse::read(repo, &refs, ignore_case)?;
    let writer = Writer::new(repo).map_err(Error::Unsupported)?;
    Ok(Plan {
        remote,
        url,
        settings,
        updater: Updater {
            repo,
            refs,
            writer,
            in_use,
            boundary: Boundary::default(),
            action: "fetch",
        },
    })
}

/// Read and check what connecting to the URL of a [`Plan`] needs, which reads the files of
/// certificates.
pub(crate) fn target(
    repo: &gix::Repository,
    url: BString,
    context: &Context<'_>,
) -> Result<Target, Error> {
    let snapshot = repo.config_snapshot();
    Ok(connection::target(
        Purpose::Fetch,
        snapshot.plumbing(),
        url,
        context,
    )?)
}

/// Gets objects from the remote and checks that they are complete.
pub(crate) struct Receiver<'a> {
    pub(crate) repo: &'a gix::Repository,
    /// Where history ends in a shallow repository.
    pub(crate) boundary: Boundary,
    pub(crate) connection: Connection,
    pub(crate) remote_refs: &'a [RemoteRef],
    pub(crate) settings: &'a Settings,
    pub(crate) progress: &'a mut dyn gix::DynNestedProgress,
    pub(crate) should_interrupt: &'a AtomicBool,
}

impl Receiver<'_> {
    /// Make everything that `map` leads to available. `known` are the ids of refs, whose objects
    /// are taken as complete.
    pub(crate) fn get(
        &mut self,
        map: &[Mapping],
        known: &HashSet<ObjectId>,
        include_tag: bool,
    ) -> Result<Keep, Error> {
        let ids = ids(map);
        let (present, mut missing): (Vec<_>, Vec<_>) =
            ids.iter().partition(|id| self.repo.has_object(**id));
        let mut common = Vec::new();
        let mut tips = Vec::new();
        match connected::check(
            self.repo,
            present.iter().copied(),
            known.iter().copied(),
            &self.boundary,
            self.should_interrupt,
        ) {
            Ok(()) => {
                if missing.is_empty() {
                    return Ok(Keep::default());
                }
                let present: HashSet<ObjectId> = present.into_iter().collect();
                common = commits(
                    self.repo,
                    self.remote_refs
                        .iter()
                        .map(|entry| entry.id)
                        .filter(|id| present.contains(id) || known.contains(id)),
                );
                tips = commits(self.repo, known.iter().copied());
            }
            // Something is there without what it leads to. If the remote were told what is there,
            // it could leave out what is missing, so ask for everything.
            Err(Stop::Incomplete) => missing.clone_from(&ids),
            Err(Stop::Interrupted) => return Err(Error::Interrupted),
        }
        let request = Request {
            wants: missing,
            common,
            tips,
            include_tag,
            algorithm: self.settings.algorithm,
            boundary: &self.boundary,
            depth: None,
        };
        let keep = receive::receive(
            self.repo,
            &mut self.connection,
            &request,
            &mut *self.progress,
            self.should_interrupt,
        )?;
        let (ids, known) = (ids, known.iter().copied());
        connected::check(self.repo, ids, known, &self.boundary, self.should_interrupt)?;
        Ok(keep)
    }

    /// Remove the `tags` that point to something whose history is not all there, and return them.
    /// What the others point to is added to `known`, so that the remote does not send it again.
    fn leave_out_incomplete(
        &self,
        tags: &mut Vec<Mapping>,
        known: &mut HashSet<ObjectId>,
    ) -> Result<Vec<Mapping>, Error> {
        let peeled: HashMap<&BStr, ObjectId> = self
            .remote_refs
            .iter()
            .filter_map(|entry| Some((entry.name.as_bstr(), entry.peeled?)))
            .collect();
        let target = |tag: &Mapping| *peeled.get(tag.remote.as_bstr()).unwrap_or(&tag.id);
        let is_complete = |ids: Vec<ObjectId>, known: &HashSet<ObjectId>| {
            let known = known.iter().copied();
            match connected::check(self.repo, ids, known, &self.boundary, self.should_interrupt) {
                Ok(()) => Ok(true),
                Err(Stop::Incomplete) => Ok(false),
                Err(Stop::Interrupted) => Err(Error::Interrupted),
            }
        };
        // Mostly all are complete, which takes one walk.
        let targets: Vec<ObjectId> = tags.iter().map(target).collect();
        if is_complete(targets.clone(), known)? {
            known.extend(targets);
            return Ok(Vec::new());
        }
        let mut left_out = Vec::new();
        for tag in std::mem::take(tags) {
            let id = target(&tag);
            if is_complete(vec![id], known)? {
                known.insert(id);
                tags.push(tag);
            } else {
                left_out.push(tag);
            }
        }
        Ok(left_out)
    }

    /// As [`Receiver::get()`], with the history of what `map` leads to limited to `depth`, or
    /// extended.
    fn get_to_depth(
        &mut self,
        depth: Depth,
        map: &[Mapping],
        known: &HashSet<ObjectId>,
        include_tag: bool,
    ) -> Result<Keep, Error> {
        // Nothing else can change the boundary while objects are received for it.
        let shallow = Locked::acquire(self.repo).map_err(Error::Shallow)?;
        self.boundary = shallow.boundary().clone();
        // There is no history to extend. Asked for more, a remote with git 2.54 would limit it.
        if self.boundary.is_empty() && !matches!(depth, Depth::Commits(_)) {
            drop(shallow);
            return self.get(map, known, include_tag);
        }
        receive::check_depth(&self.connection, depth)?;

        // gix writes the boundary before it is known whether all objects are there.
        let copy = shallow.copy().map_err(Error::Shallow)?;
        let ids = ids(map);
        let request = Request {
            // Only the remote knows what a depth changes, so ask even if all refs are as before.
            wants: ids.clone(),
            common: Vec::new(),
            tips: commits(self.repo, known.iter().copied()),
            include_tag,
            algorithm: self.settings.algorithm,
            boundary: &self.boundary,
            depth: Some((depth, copy.path())),
        };
        let keep = receive::receive(
            self.repo,
            &mut self.connection,
            &request,
            &mut *self.progress,
            self.should_interrupt,
        )?;
        let boundary = copy.read().map_err(Error::Shallow)?;
        check_boundary(self.repo, boundary.without(&self.boundary))?;

        // Refs that are not fetched may lead to a commit that is no longer at the boundary too, so
        // what it leads to has to be there. No ref is known to be complete, as what was known goes
        // by the old boundary.
        let parents = self
            .boundary
            .without(&boundary)
            .filter_map(|id| self.repo.find_commit(id).ok())
            .flat_map(|commit| commit.parent_ids().map(gix::Id::detach).collect::<Vec<_>>());
        connected::check(
            self.repo,
            ids.into_iter().chain(parents),
            [],
            &boundary,
            self.should_interrupt,
        )?;
        // Before the refs, or they would lead to commits without parents for a moment.
        shallow.commit(&boundary).map_err(Error::Shallow)?;
        self.boundary = boundary;
        Ok(keep)
    }
}

/// Fail if one of the `added` commits cannot be at the boundary of `repo`: git could not use the
/// repository then.
fn check_boundary(
    repo: &gix::Repository,
    added: impl Iterator<Item = ObjectId>,
) -> Result<(), Error> {
    for id in added {
        // One that is not there does no harm.
        let is_commit = id.kind() == repo.object_hash()
            && repo
                .try_find_header(id)
                .map_err(|err| Error::Objects(err.into()))?
                .is_none_or(|header| header.kind().is_commit());
        if !is_commit {
            return Err(Error::Protocol(format!(
                "the history cannot end at {id}, which is not a commit"
            )));
        }
    }
    Ok(())
}

/// The ids that `map` has, each once.
fn ids(map: &[Mapping]) -> Vec<ObjectId> {
    let mut seen = HashSet::new();
    map.iter()
        .map(|mapping| mapping.id)
        .filter(|id| seen.insert(*id))
        .collect()
}

/// The commits that `ids` lead to, each once.
fn commits(repo: &gix::Repository, ids: impl Iterator<Item = ObjectId>) -> Vec<ObjectId> {
    let mut seen = HashSet::new();
    ids.filter_map(|id| connected::commit(repo, id))
        .filter(|id| seen.insert(*id))
        .collect()
}

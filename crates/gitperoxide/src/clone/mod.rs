//! Cloning a repository over HTTP(S), with a worktree.
//!
//! [`prepare()`] makes a new repository from the one at a URL, like `git clone <url> <directory>`:
//! it creates the repository, sets up the remote, receives all branches and tags with their
//! history, points `HEAD` to the branch that the remote's `HEAD` points to, and checks it out.
//! No `git` is needed, and no hook, filter, credential helper or other program is run unless the
//! caller asks for it. [`Prepare::run_filters()`] asks for filter drivers, and with them for what
//! they start, such as the credential helpers of `git-lfs` (see the
//! [checkout documentation](crate::checkout#filter-drivers)).
//!
//! # What is created
//!
//! - The directory, and those above it, where they do not exist. A directory that exists must be
//!   empty.
//! - The remote, called `origin` or as `clone.defaultRemoteName` says, with the URL as it was
//!   given.
//! - `refs/remotes/<name>/*` for the remote's branches, `refs/remotes/<name>/HEAD` for its `HEAD`,
//!   and all its tags, as packed refs. What other refspecs the configuration has for a remote of
//!   this name is fetched too.
//! - The branch that the remote's `HEAD` points to, with its upstream, and the index and worktree
//!   for it. If the remote does not tell, it is the branch with the same value that git would take
//!   (`init.defaultBranch`, `master`, or the first one). Where no branch has it, `HEAD` is
//!   detached. Where the remote's `HEAD` has no value, as in an empty repository, so has that of
//!   the clone, and nothing is checked out.
//! - The object format is that of the remote.
//!
//! # If it fails
//!
//! The clone is made in the directory itself, and is complete only once [`Prepare::execute()`]
//! returned. If it fails or is interrupted, what it made is removed: the `.git`, and the directory,
//! if the clone created it and nothing else is in it. A directory that was there stays, as do the
//! ones that were created above it. If the directory is moved, or removed and something else is put
//! there, while the clone is going on, it fails, and neither changes nor removes what is there.
//! Received objects, or files that are missing there, may be added to it. If the process is killed,
//! or a file cannot be removed, `.git` remains.
//!
//! [`Error::Checkout`] is the exception: everything was received, but the files could not be
//! checked out, so the repository is kept, as git does. It has no index. The caller can remove it,
//! or open it and check out again:
//!
//! - If a file could not be written, or one that another program put there was in the way, use
//!   [`checkout::tree()`](crate::checkout::tree()) with the commit of `HEAD` and
//!   [`Mode::Force`](crate::checkout::Mode::Force). This overwrites files that are in the way. The
//!   other mode takes the missing index for a staged deletion of everything, and writes nothing.
//!   Where the repository has submodules and `submodule.recurse` is set, open it with
//!   `submodule.recurse=false` as an override first. Where the clone was made with
//!   [`Prepare::skip_hooks()`], use
//!   [`checkout::Prepare::skip_hooks()`](crate::checkout::Prepare::skip_hooks) too.
//! - If it is [`checkout::Error::Unsupported`], that fails in
//!   the same way. Without [`Prepare::run_filters()`], this includes every repository that uses
//!   Git LFS, where LFS is configured, as its filter is a program. Opened with options that do not
//!   read the configuration of the user and the system, the files are written as LFS pointers.
//!   Other settings from there, such as `core.autocrlf`, do not apply then either.
//! - If it is [`checkout::Error::Filter`], a required filter driver failed, such as `git-lfs`
//!   where its server cannot be reached, and nothing was written. Check out again as above with
//!   [`checkout::Prepare::run_filters()`] once the driver can work.
//!
//! # Settings
//!
//! The configuration is read as [`Prepare::with_open_options()`] says, by default as `gix::open()`
//! does. That includes the one of Git for Windows, for which gix may run `git` to find it if it is
//! not where it usually is. Open the repository with the same options later, so that the same
//! settings apply.
//!
//! These are followed, in addition to those of a [`fetch`](crate::fetch#settings) and a
//! checkout: `clone.defaultRemoteName`, `init.defaultBranch`,
//! `branch.autoSetupRebase`, `core.logAllRefUpdates`, and `init.templateDir` and
//! `GIT_TEMPLATE_DIR`, whose files are copied into the repository.
//!
//! Those of the HTTP client are followed as a [`push`](crate::push#settings-of-the-http-client)
//! follows them. What `git -c` passes to the programs it runs (`GIT_CONFIG_PARAMETERS`) is not
//! read.
//!
//! A clone fails with [`Error::Unsupported`] for what makes a fetch fail that way, and if one of
//! these applies. That is before anything is sent, except for an identity that cannot be used for
//! the reflog, which is known once the refs are listed, before anything is received:
//!
//! - the URL has a user name or password (other than the user name of an ssh URL, which
//!   `url.<base>.insteadOf` may rewrite), or names a remote helper (`<name>::<address>`),
//! - the configuration has another URL for a remote of the same name,
//! - git would run a `post-checkout` or `post-index-change` hook, also one of the template, unless
//!   [`Prepare::skip_hooks()`] is used,
//! - the template has files that would change what the repository is, such as `config` or `HEAD`,
//! - a setting that only gix has puts parts of the repository elsewhere
//!   (`gitoxide.core.refsNamespace`, `gitoxide.core.shallowFile`),
//! - the directory is there and belongs to another user, unless `safe.directory` lists it. That the
//!   open options enforce trust does not change this.
//!
//! A query in the URL is written to the configuration and the reflog, as git does, so do not put a
//! token there.
//!
//! # Differences from git
//!
//! Besides the refusals above and the differences of a fetch and a checkout:
//!
//! - Negative refspecs (`^refs/heads/x`) that the configuration has for the remote apply, as for a
//!   fetch. git's clone ignores them. If one excludes the branch that the remote's `HEAD` points
//!   to, `HEAD` is detached.
//! - A clone of a shallow repository fails. git makes a shallow one.
//! - If it is interrupted before files are checked out, nothing remains, while git keeps the
//!   repository once it was received. Files that other programs put into a directory that the clone
//!   created are kept. git removes them.
//! - `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE` and other variables that name parts of a
//!   repository are not read.
//! - Where no template is configured, the files of the one that comes with git are not copied, but
//!   similar samples written, which do nothing. Hooks that an administrator added to git's are not
//!   found.
//! - A hook that comes with the files themselves (a relative `core.hooksPath`) is not run, nor
//!   reported.
//! - Refs and objects are stored in files, whatever `init.defaultRefStorageFormat`,
//!   `init.defaultRefFormat` and `init.defaultObjectStorageFormat` say, and
//!   `init.defaultSubmodulePathConfig` is not followed.
//! - A tag that the remote's `HEAD` points to is not recorded as `refs/remotes/<name>/HEAD`, and a
//!   branch called `HEAD` is not fetched, as its tracking ref would have that name.
//! - On Windows, `.git` is not hidden, and `core.symlinks=false` is written unless it is set
//!   somewhere, as Git for Windows sets it by default.

mod create;
mod destination;
mod error;
mod head;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::refs::FullName;

pub use crate::connection::ConfigureClientFn;
use crate::connection::{self, Credentials, Purpose};
use crate::fetch::map::{self, InFetchHead, Mapping};
use crate::fetch::{self, Plan, Receiver, Source, check_interrupt, connected, receive};
use crate::http_settings::Context;
use crate::ref_update::{Resolved, Writer, without_replacements, write_new_packed_refs};
use crate::remote_config::Tags;
use crate::shallow::Boundary;
use crate::{checkout, hooks};

pub use error::Error;

use destination::Destination;
use head::Choice;

/// What `HEAD` of the new repository is.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Head {
    /// It points to this branch, which exists.
    Branch(FullName),
    /// It is detached at this commit.
    Detached(ObjectId),
    /// It points to this branch, which does not exist, as the remote has no commit for it.
    Unborn(FullName),
}

/// The result of a clone.
#[non_exhaustive]
pub struct Outcome {
    /// The new repository.
    pub repository: gix::Repository,
    /// The URL fetched from, after rewriting.
    pub url: BString,
    /// The name of the remote.
    pub remote_name: BString,
    /// What `HEAD` is.
    pub head: Head,
    /// What was checked out. `None` if `HEAD` is unborn.
    pub checkout: Option<checkout::Outcome>,
}

impl std::fmt::Debug for Outcome {
    /// Shows no user name, password and query of the URL.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Outcome {
            repository,
            url,
            remote_name,
            head,
            checkout,
        } = self;
        f.debug_struct("Outcome")
            .field("repository", repository)
            .field("url", &crate::redact::Url(url.as_ref()))
            .field("remote_name", remote_name)
            .field("head", head)
            .field("checkout", checkout)
            .finish()
    }
}

/// Start configuring a clone of the repository at `url` into `directory`, which must not exist or
/// be an empty directory.
///
/// See the [module documentation](self) for what is created, and what is left if it fails.
pub fn prepare(url: &BStr, directory: impl Into<PathBuf>) -> Prepare {
    Prepare {
        url: url.to_owned(),
        directory: directory.into(),
        credentials: Credentials::None,
        configure_client: None,
        options: gix::open::Options::default(),
        skip_hooks: false,
        skip_tls_settings: false,
        skip_proxy_settings: false,
        run_filters: false,
    }
}

/// A clone that is being configured. Run it with [`Prepare::execute()`].
pub struct Prepare {
    url: BString,
    directory: PathBuf,
    credentials: Credentials,
    configure_client: Option<Box<ConfigureClientFn>>,
    options: gix::open::Options,
    skip_hooks: bool,
    skip_tls_settings: bool,
    skip_proxy_settings: bool,
    run_filters: bool,
}

impl Prepare {
    /// Use `authenticate` to obtain credentials when the remote asks for them.
    ///
    /// They are only sent over https, to the host and port of the URL, as described for
    /// [`fetch::Prepare::with_credentials()`](crate::fetch::Prepare::with_credentials).
    ///
    /// Without this or [`Prepare::with_credential_helpers()`], no credentials are sent and no
    /// credential helper is run. The last of the two calls applies.
    pub fn with_credentials(mut self, authenticate: gix::remote::AuthenticateFn<'static>) -> Self {
        self.credentials = Credentials::Callback(authenticate);
        self
    }

    /// Obtain credentials from the configured credential helpers, without ever prompting the user,
    /// as
    /// [`with_credential_helpers()`](crate::fetch::Prepare::with_credential_helpers) of a fetch
    /// does.
    pub fn with_credential_helpers(mut self) -> Self {
        self.credentials = Credentials::Helpers;
        self
    }

    /// Adjust the HTTP client before it is built, as described for
    /// [`fetch::Prepare::with_http_client()`](crate::fetch::Prepare::with_http_client), also about
    /// its timeout of 30 seconds without receiving anything.
    pub fn with_http_client(mut self, configure: Box<ConfigureClientFn>) -> Self {
        self.configure_client = Some(configure);
        self
    }

    /// Pass over git's settings of TLS, as
    /// [`fetch::Prepare::skip_tls_settings()`](crate::fetch::Prepare::skip_tls_settings) does.
    pub fn skip_tls_settings(mut self, skip: bool) -> Self {
        self.skip_tls_settings = skip;
        self
    }

    /// Neither follow nor refuse git's settings of proxies, as
    /// [`fetch::Prepare::skip_proxy_settings()`](crate::fetch::Prepare::skip_proxy_settings) does.
    pub fn skip_proxy_settings(mut self, skip: bool) -> Self {
        self.skip_proxy_settings = skip;
        self
    }

    /// Open the new repository with `options`, which say what configuration is read, and may
    /// override settings. The default is that of `gix::open()`.
    ///
    /// Variables of the environment that name parts of a repository are left out, and trust that
    /// the options enforce is not.
    ///
    /// A filter of configuration sections set in `options` does not apply to the `http.*` and
    /// `credential.*` settings, which are read from the sections gix trusts by default.
    pub fn with_open_options(mut self, options: gix::open::Options) -> Self {
        self.options = options;
        self
    }

    /// Go on without running the hooks git would run, instead of failing if there are any.
    pub fn skip_hooks(mut self, skip: bool) -> Self {
        self.skip_hooks = skip;
        self
    }

    /// Run the filter drivers of the configuration in the checkout, as
    /// [`checkout::Prepare::run_filters()`] describes, instead of failing if one applies. A
    /// failure of a required driver leaves the repository with [`Error::Checkout`]; the checkout
    /// can be done again with [`checkout::tree()`] in [`checkout::Mode::Force`].
    pub fn run_filters(mut self, run: bool) -> Self {
        self.run_filters = run;
        self
    }

    /// Clone.
    ///
    /// `should_interrupt` is checked until the first file is checked out. After that, the clone
    /// runs to the end.
    pub fn execute(
        self,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Error> {
        check_url(self.url.as_bstr())?;
        if should_interrupt.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        let mut destination = Destination::create(&self.directory)?;
        // All that has files open is dropped when this returns, before they are removed.
        let result = self.run(&mut destination, progress, should_interrupt);
        if matches!(result, Ok(_) | Err(Error::Checkout { .. })) {
            destination.keep();
        }
        result
    }

    fn run(
        self,
        destination: &mut Destination,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Error> {
        let Prepare {
            url,
            directory: _,
            mut credentials,
            configure_client,
            options,
            skip_hooks,
            skip_tls_settings,
            skip_proxy_settings,
            run_filters,
        } = self;
        let url = url.as_bstr();

        let repo = create::repository(destination, &options)?;
        let destination = &*destination;
        let name = create::remote_name(repo.config_snapshot().plumbing())?;
        let name = name.as_bstr();
        create::apply_template(&repo, destination)?;
        create::configure(&repo, destination, name, url)?;
        let reopen = || -> Result<gix::Repository, Error> {
            let repo = create::open(destination, &options)?;
            create::check_only_url(&repo, name, url)?;
            Ok(repo)
        };
        let repo = reopen()?;
        if !skip_hooks {
            hooks::refuse(&repo, &["post-checkout", "post-index-change"])
                .map_err(Error::Unsupported)?;
        }
        let rebase = create::sets_up_rebase(repo.config_snapshot().plumbing())?;
        let default_branch = head::default_branch(repo.config_snapshot().plumbing());
        let from = Source::Remote(name.to_owned());
        let Plan {
            remote,
            url: fetch_url,
            settings,
            ..
        } = fetch::plan(&repo, &from, &[], None, skip_hooks)?;
        // git is still in the directory it was started in when it reads the files of certificates.
        let context = Context {
            base: None,
            skip_tls: skip_tls_settings,
            skip_proxy: skip_proxy_settings,
            remote: Some(&remote),
        };
        let target = fetch::target(&repo, fetch_url, &context)?;
        check_interrupt(should_interrupt)?;

        let fetched_from = target.written.clone();
        let mut connection = connection::connect(
            Purpose::Fetch,
            settings.version,
            target,
            &repo,
            &mut credentials,
            configure_client.map(|configure| Arc::new(Mutex::new(configure))),
            progress,
        )?;
        let format = connection::object_format(&connection.handshake.capabilities)?;
        let repo = if format == repo.object_hash() {
            repo
        } else {
            create::set_object_format(destination, format)?;
            reopen()?
        };
        let Plan {
            mut settings,
            updater,
            ..
        } = fetch::plan(&repo, &from, &[], None, skip_hooks)?;
        // git's clone gets all tags, whatever `tagOpt` says about later fetches.
        settings.tags = Tags::All;
        settings.merge = Default::default();
        let mut prefixes = map::prefixes(&settings);
        prefixes.push("HEAD".into());
        let listed = receive::list_refs(&mut connection, prefixes, progress)?;
        check_interrupt(should_interrupt)?;

        let stored = without_replacements(&repo);
        let mut map = if listed.refs.is_empty() {
            // A refspec may name a ref, which an empty repository does not have.
            Vec::new()
        } else {
            map::build(
                &listed.refs,
                &settings,
                &updater.refs,
                repo.object_hash(),
                Some(&|_| false),
            )?
        };
        let choice =
            head::choose(&listed, &map, default_branch.as_ref()).map_err(Error::Unsupported)?;
        let writer = updater.writer;
        check_committer(&writer, &choice)?;
        if let Choice::Detached(id) = choice {
            map.push(Mapping {
                remote: "HEAD".into(),
                id,
                local: None,
                force: false,
                fetch_head: InFetchHead::NotForMerge,
            });
        }

        // Packs are kept until refs point to what is in them.
        let keep = if map.is_empty() {
            None
        } else {
            // Where it is gone, the directories for packs would be created again.
            destination.check()?;
            let mut receiver = Receiver {
                repo: &stored,
                boundary: Boundary::default(),
                connection,
                remote_refs: &listed.refs,
                settings: &settings,
                progress,
                should_interrupt,
            };
            Some(receiver.get(&map, &Default::default(), false)?)
        };
        check_interrupt(should_interrupt)?;

        // Receiving takes the most time.
        destination.check()?;
        let message = format!("clone: from {}", without_user(url));
        let head = write_refs(&stored, &writer, &map, &choice, name, &message)?;
        drop(keep);
        if let Head::Branch(branch) | Head::Unborn(branch) = &head {
            let short = branch.as_bstr().strip_prefix(b"refs/heads/");
            let short = short.expect("a branch was chosen").as_bstr();
            create::configure_branch(destination, short, name, rebase)?;
        }

        // What was written to the configuration since applies from here on.
        let repository = reopen()?;
        let commit = match &head {
            Head::Branch(_) | Head::Detached(_) => Some(
                repository
                    .head_id()
                    .map_err(|err| Error::Ref(err.into()))?
                    .detach(),
            ),
            Head::Unborn(_) => None,
        };
        let checkout = commit
            .map(|commit| {
                // As `git clone`, which sends no `ref` where `HEAD` is detached.
                let ref_name = match &head {
                    Head::Branch(branch) => Some(branch.as_ref()),
                    _ => None,
                };
                let filters = (run_filters, ref_name);
                checkout::fresh(&repository, commit, filters, progress, should_interrupt)
            })
            .transpose();
        destination.check()?;
        let checkout = checkout.map_err(|source| match source {
            checkout::Error::Interrupted => Error::Interrupted,
            source => Error::Checkout {
                directory: destination.directory().to_owned(),
                source,
            },
        })?;
        Ok(Outcome {
            repository,
            url: fetched_from,
            remote_name: name.to_owned(),
            head,
            checkout,
        })
    }
}

/// Refuse a URL that must not be written to the configuration. What it is rewritten to is checked
/// later, like the URL of a fetch.
fn check_url(url: &BStr) -> Result<(), Error> {
    // git takes `<name>::<address>` for the address of a remote helper. It may be a URL in turn.
    let helper = url.find("::").is_some_and(|end| {
        url[..end]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(byte))
    });
    if helper {
        return Err(Error::Unsupported("a URL for a remote helper".into()));
    }
    // The error of gix has the whole URL in it.
    let parsed = gix::url::parse(url)
        .map_err(|_| Error::Unsupported("a clone URL that gix cannot read".into()))?;
    let is_ssh = parsed.scheme == gix::url::Scheme::Ssh;
    if parsed.password().is_some() || (parsed.user().is_some() && !is_ssh) {
        return Err(Error::Unsupported("credentials in the URL".into()));
    }
    Ok(())
}

/// `url` as git shows it in the reflog: without the user name, which only an ssh URL has here. That
/// may be one like `user@host:path`.
fn without_user(url: &BStr) -> BString {
    let (start, end) = match url.find("://") {
        Some(scheme) => (scheme + 3, "/"),
        None => (0, ":"),
    };
    let authority = match url[start..].split_once_str(end) {
        Some((authority, _)) => authority,
        None if start == 0 => return url.to_owned(),
        None => &url[start..],
    };
    if start == 0 && authority.contains(&b'/') {
        // A path.
        return url.to_owned();
    }
    match authority.rfind_byte(b'@') {
        Some(at) => [url[..start].as_bytes(), url[start + at + 1..].as_bytes()]
            .concat()
            .into(),
        None => url.to_owned(),
    }
}

/// Fail if a reflog line is to be written and there is no committer for it, so that this is known
/// before anything is received.
fn check_committer(writer: &Writer<'_>, choice: &Choice) -> Result<(), Error> {
    let Some(reason) = writer.committer_error() else {
        return Ok(());
    };
    let logged = match choice {
        Choice::Branch { name, tracking, .. } => [Some(name), tracking.as_ref()]
            .into_iter()
            .flatten()
            .any(|name| writer.logs(name.as_bstr())),
        Choice::Detached(_) => false,
        Choice::Unborn(_) => return Ok(()),
    };
    if logged || writer.logs("HEAD".into()) {
        return Err(Error::Unsupported(reason.to_owned()));
    }
    Ok(())
}

/// Write what was fetched, and `HEAD`.
fn write_refs(
    repo: &gix::Repository,
    writer: &Writer<'_>,
    map: &[Mapping],
    choice: &Choice,
    remote: &BStr,
    message: &str,
) -> Result<Head, Error> {
    let no_commit = |id: &ObjectId| {
        Error::Ref(format!("HEAD of the remote leads to {id}, which is no commit").into())
    };
    let mut refs: BTreeMap<BString, ObjectId> = map
        .iter()
        .filter_map(|entry| Some((entry.local.as_ref()?.as_bstr().to_owned(), entry.id)))
        .collect();
    let tracking = match choice {
        Choice::Branch { tracking, .. } => tracking.as_ref(),
        _ => None,
    };
    let remote_head = FullName::try_from(BString::from(
        [b"refs/remotes/", remote.as_bytes(), b"/HEAD"].concat(),
    ))
    .map_err(|err| Error::Ref(err.into()))?;
    if tracking.is_some() {
        // A branch called `HEAD` would be stored there too.
        refs.remove(remote_head.as_bstr());
    }
    write_new_packed_refs(repo, &refs).map_err(Error::Ref)?;

    match choice {
        Choice::Branch { name, id, tracking } => {
            if connected::commit(repo, *id) != Some(*id) {
                return Err(no_commit(id));
            }
            if let Some(tracking) = tracking.clone().filter(|name| *name != remote_head) {
                writer
                    .set_symbolic(&remote_head, tracking, *id, None, message)
                    .map_err(Error::Ref)?;
            }
            writer.point_new_head_to(name.clone()).map_err(Error::Ref)?;
            let branch = Resolved {
                name: name.clone(),
                symbolic: Vec::new(),
                final_name: name.clone(),
                value: refs.get(name.as_bstr()).copied(),
            };
            writer
                .update(&branch, Some(name), *id, message)
                .map_err(Error::Ref)?;
            Ok(Head::Branch(name.clone()))
        }
        Choice::Detached(id) => {
            let commit = connected::commit(repo, *id).ok_or_else(|| no_commit(id))?;
            writer
                .detach_new_head(commit, message)
                .map_err(Error::Ref)?;
            Ok(Head::Detached(commit))
        }
        Choice::Unborn(name) => {
            writer.point_new_head_to(name.clone()).map_err(Error::Ref)?;
            Ok(Head::Unborn(name.clone()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_with_credentials_are_refused() {
        for url in [
            "https://token@host/x",
            "https://user:password@host/x",
            "HTTPS://token@host/x",
            "https::https://token@host/x",
            "a-b::https://token@host/x",
            "a.b::https://token@host/x",
            "a+b::https://token@host/x",
            "ssh://git:password@host/x",
            "git://user@host/x",
        ] {
            let err = check_url(url.into()).expect_err(url).to_string();
            assert!(!err.contains("token") && !err.contains("password"), "{err}");
        }
        for url in [
            "https://host/x",
            "http://host:8080/x?a=b",
            "git@host:x",
            "ssh://git@host/x",
            "https://[::1]/x",
        ] {
            assert!(check_url(url.into()).is_ok(), "{url}");
        }
    }

    #[test]
    fn user_names_are_left_out_of_reflogs() {
        for (url, shown) in [
            ("https://host/x@y", "https://host/x@y"),
            ("ssh://git@host/x", "ssh://host/x"),
            ("git@host:x", "host:x"),
            ("host:x@y", "host:x@y"),
            ("a/b@c:d", "a/b@c:d"),
            ("ssh://git@host", "ssh://host"),
        ] {
            assert_eq!(without_user(url.into()), shown);
        }
    }
}

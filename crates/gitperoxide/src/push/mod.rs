//! A receive-pack client over HTTP(S) (protocol v0/v1).
//!
//! A push sends any number of updates that create, update or delete refs, each under an
//! [`Expect`], optionally atomically and with push options. A new value that leads to neither a
//! commit nor a tag pointing to one is rejected with [`Error::Unsupported`] before any update is
//! sent: after the handshake, or before connecting if the remote has several push URLs.
//!
//! # Where a push goes
//!
//! [`prepare()`] pushes to every push URL of a configured remote, and [`prepare_url()`] to one
//! URL. The remotes and URL rewrites (`url.<base>.insteadOf` and `pushInsteadOf`) are read from
//! the repository's configuration as git reads them, from the snapshot gix made when the
//! repository was opened; changes made with `config_snapshot_mut()` apply. Two things that gix
//! reads differently remain: `GIT_CONFIG_PARAMETERS`, with which `git -c` passes settings to the
//! programs it runs, is not read, and `includeIf "hasconfig:remote.*.url:"` follows gix's rules.
//!
//! A push fails with [`Error::Unsupported`] before anything is sent if
//!
//! - gix does not fully trust the repository, such as one owned by another user that
//!   `safe.directory` does not list, where git refuses to work,
//! - the settings of any remote, branch or URL rewrite have a value, or lack one, on which git
//!   fails when it reads them,
//! - `remotes.<name>` makes the name a group of remotes, `remote.<name>.vcs` names a program for
//!   the push, or `remote.<name>.mirror` is true, with which git refuses to push given refs,
//! - `transfer.credentialsInUrl` or `protocol.allow` (also per protocol, and
//!   `GIT_ALLOW_PROTOCOL`) forbids the URL.
//!
//! Settings that only change what `git push` does on its own (`push.*`, `remote.<name>.push`)
//! are not used, since the caller gives the updates. `http.<url>.extraHeader` and
//! `http.<url>.followRedirects`, which git applies to matching URLs, are not read.
//!
//! # Remote-tracking refs
//!
//! For each update the remote accepted or already had, the remote-tracking ref that the remote's
//! fetch refspecs map it to is updated.
//!
//! # Differences from git
//!
//! Besides the refusals above, these cases have another result than in git 2.56:
//!
//! - A ref that matches a negative fetch refspec has no remote-tracking ref. git does not follow
//!   a negative refspec there in some cases, against its documentation.
//! - A fetch refspec with an empty destination (`refs/heads/main:`) is passed over like one without
//!   a destination, and the next one that matches applies. git updates no remote-tracking ref.
//! - `[remote ""]` is no remote. git counts it as one that pushes to its `url`, so that a push to
//!   that URL updates no remote-tracking refs if another remote has it, too.
//! - For a remote with a `pushurl` and no `url`, git also takes the name of the remote for a URL
//!   when it applies `pushInsteadOf` and `transfer.credentialsInUrl`. Here only the `pushurl`
//!   counts.
//! - After a server that answers with the "dumb" HTTP protocol, git goes on to the next push URL.
//!   Here the push stops.

mod error;
mod objects;
mod pack;
mod report;
mod tracking;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::protocol::transport::client::blocking_io::{Transport, http};
use gix::protocol::transport::client::{MessageKind, WriteMode};
use gix::protocol::transport::{Protocol, Service};

use crate::remote_config::{self, Remotes};

pub use error::{Error, Failure};

/// A function that adjusts the `reqwest` client before it is built, for example to add a root
/// certificate, set a proxy or a timeout.
pub type ConfigureClientFn = http::reqwest::ConfigureClientFn;

/// What the value of the remote ref must be for an [`Update`] to be sent.
///
/// A deletion is only subject to the expected value of [`Expect::Exactly`] and
/// [`Expect::Absent`]; under [`Expect::FastForward`] and [`Expect::Force`] it is sent whatever the
/// remote's value is, even if the remote does not have the ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// Create the ref if the remote does not have it; otherwise only send the update if it is a
    /// fast-forward from the remote's current value.
    FastForward,
    /// Send the update whatever the remote's current value is, even if the update is not a
    /// fast-forward, the ref is an existing tag, or the remote's value is not available locally.
    Force,
    /// Only send the update if the remote ref currently points to this object, and then send it as
    /// [`Expect::Force`] would. The object does not need to be available locally.
    ///
    /// With the null id, this is the same as [`Expect::Absent`].
    Exactly(gix::ObjectId),
    /// Only send the update if the remote does not have the ref. If the remote already has the
    /// new value, nothing is sent and the result is [`Status::UpToDate`].
    Absent,
}

/// One ref to update on the remote.
#[derive(Debug, Clone)]
pub struct Update {
    /// The new value of the remote ref, or `None` to delete it.
    pub local: Option<gix::ObjectId>,
    /// The full name of the ref on the remote, like `refs/heads/main`.
    pub remote_ref: gix::refs::FullName,
    /// The condition under which the update is sent.
    pub expect: Expect,
}

/// Why an update was not applied.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rejection {
    /// The update is not a fast-forward from the remote's current value.
    NonFastForward,
    /// The remote ref points to an object that is not available locally, so whether the update is
    /// a fast-forward cannot be determined. Fetching first resolves this.
    FetchFirst,
    /// The remote ref is a tag (below `refs/tags/`) that already exists. Tags are not moved
    /// unless forced, even when the update is a fast-forward.
    AlreadyExists,
    /// The remote's value or the new value is not a commit (or a tag pointing to one), so the
    /// update cannot be a fast-forward and needs to be forced.
    NeedsForce,
    /// The remote's value differs from what [`Expect`] required.
    Stale,
    /// The remote does not accept deleting refs: it does not advertise `delete-refs`.
    DeletesNotSupported,
    /// The push is atomic and another update was rejected before sending, so nothing was sent.
    AtomicPushFailed,
    /// The update was sent, but the remote reported no status for it, so whether it was applied
    /// is unknown.
    NotReported,
    /// The remote refused the update, with the reason it gave.
    Remote(String),
}

/// The result for one ref.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
    /// The remote ref now has the requested value.
    Ok,
    /// The remote ref already had the requested value, so the update was not sent.
    UpToDate,
    /// The remote ref was not changed, or for [`Rejection::NotReported`], may not have been.
    Rejected(Rejection),
    /// The update was to be sent, but the push to this URL failed, for the reason in
    /// [`Destination::error`]. If it failed while or after the request was sent, whether the
    /// remote applied the update is unknown.
    Failed,
}

/// The result of an [`Update`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RefOutcome {
    /// The full name of the ref on the remote.
    pub remote_ref: gix::refs::FullName,
    /// What happened to it.
    pub status: Status,
    /// Set if the status is [`Status::Ok`] or [`Status::UpToDate`] but updating the
    /// remote-tracking ref failed ([`Error::TrackingRef`]). The remote ref has the requested value
    /// either way.
    pub tracking_ref_error: Option<Arc<Error>>,
}

/// The result of a push to one URL.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Destination {
    /// The URL pushed to, after rewriting.
    pub url: BString,
    /// One entry per requested update, in the order they were added. Empty if the push to this
    /// URL failed before it was decided what to send.
    pub updates: Vec<RefOutcome>,
    /// Why the push to this URL failed, other than by the remote refusing updates.
    pub error: Option<Arc<Error>>,
}

/// The result of a push that failed for none of its URLs. A remote may have refused updates,
/// which their [`Status`] tells.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Outcome {
    /// One entry per push URL, in order. A push has at least one.
    pub destinations: Vec<Destination>,
}

/// Start configuring a push to the remote called `name` in the configuration of `repo`.
///
/// Like git, the push goes to every push URL of the remote, one after the other: each
/// `remote.<name>.pushurl`, or each `url` if there is none, after rewriting. See
/// [`Prepare::execute()`] for what happens when one of them fails, and the
/// [module documentation](self) for the settings that are read.
///
/// With several push URLs, updates with values that cannot be pushed ([`Error::Unsupported`]) are
/// refused before connecting, even if a remote already has the value, so that the push does not
/// stop after some of the URLs.
///
/// For a `gix::Remote`, pass its name; changes made to it in memory do not apply. If it has no
/// name, use [`prepare_url()`].
pub fn prepare<'repo>(repo: &'repo gix::Repository, name: &BStr) -> Prepare<'repo> {
    Prepare::new(repo, To::Remote(name.to_owned()))
}

/// Start configuring a push to `url`, after rewriting.
///
/// Like git since 2.56, remote-tracking refs are updated if exactly one configured remote has the
/// URL among its push URLs. The URLs are compared as they are written, after rewriting, so pass
/// the URL as it was configured: the URL of a `gix::Remote` is normalized and may not match.
///
/// If `url` is also the name of a configured remote, git pushes to that remote. Here the push goes
/// to `url`, and no remote-tracking refs are updated.
pub fn prepare_url<'repo>(repo: &'repo gix::Repository, url: &BStr) -> Prepare<'repo> {
    Prepare::new(repo, To::Url(url.to_owned()))
}

/// What the caller asked to push to.
enum To {
    Remote(BString),
    Url(BString),
}

/// A push that is being configured. Run it with [`Prepare::execute()`].
pub struct Prepare<'repo> {
    repo: &'repo gix::Repository,
    to: To,
    updates: Vec<Update>,
    credentials: Credentials,
    configure_client: Option<Box<ConfigureClientFn>>,
    quiet: bool,
    atomic: bool,
    push_options: Vec<BString>,
}

impl<'repo> Prepare<'repo> {
    fn new(repo: &'repo gix::Repository, to: To) -> Prepare<'repo> {
        Prepare {
            repo,
            to,
            updates: Vec::new(),
            credentials: Credentials::None,
            configure_client: None,
            quiet: false,
            atomic: false,
            push_options: Vec::new(),
        }
    }

    /// Add an update to send.
    pub fn update(mut self, update: Update) -> Self {
        self.updates.push(update);
        self
    }

    /// Use `authenticate` to obtain credentials when the remote asks for them.
    ///
    /// When the remote answers the initial request with 401, `authenticate` is called with
    /// [`Action::Get`](gix::credentials::helper::Action::Get), then with the outcome's `store()`
    /// action if the remote accepts the credentials, or its `erase()` action if it refuses them.
    /// Errors returned for `store()` and `erase()` are ignored, as git ignores failing credential
    /// helpers there.
    ///
    /// Credentials are only sent over https, and only to the host and port of the push URL (or
    /// from `http://host` to `https://host` on the same port or from port 80 to 443). When a
    /// redirect leads elsewhere and the remote asks for credentials there, `authenticate` is not
    /// called and the push fails with [`Error::Authentication`]; git would ask for credentials
    /// for the new location. To push there, change the remote's URL. The URL in the `Get`
    /// context is the one the credentials will be sent to, which differs from the push URL after
    /// a redirect.
    ///
    /// With several push URLs, `authenticate` is called for each that asks for credentials, with
    /// that URL in the context. One that returns the same credentials for every URL sends them to
    /// all of these hosts.
    ///
    /// Without this or [`Prepare::with_credential_helpers()`], no credentials are sent and no
    /// credential helper is run. The last of the two calls applies.
    pub fn with_credentials(mut self, authenticate: gix::remote::AuthenticateFn<'static>) -> Self {
        self.credentials = Credentials::Callback(authenticate);
        self
    }

    /// Obtain credentials from the configured credential helpers (`credential.helper` and
    /// `credential.<url>.*`), as git does. Helpers are selected by the URL the credentials will be
    /// sent to, which is the new location after a redirect.
    ///
    /// Unlike git, the user is never prompted, neither on the terminal nor through an askpass
    /// program: if the helpers do not provide complete credentials, the push fails with
    /// [`Error::Authentication`]. See [`Prepare::with_credentials()`] for when helpers are run.
    pub fn with_credential_helpers(mut self) -> Self {
        self.credentials = Credentials::Helpers;
        self
    }

    /// Adjust the HTTP client before it is built.
    ///
    /// The client starts without a timeout for the whole request, since sending a pack may take
    /// arbitrarily long. `configure` runs after that default is applied, so it can set one.
    /// Without a timeout, a push to a server that stops responding does not return: set one
    /// (`builder.timeout(..)`) if that matters more than pushes that legitimately take long.
    ///
    /// This is also where to add root certificates or a client certificate: git's `http.ssl*`
    /// settings are not read. Use the `reqwest` re-exported as [`crate::reqwest`].
    ///
    /// Redirects cannot be configured here, since gix sets the redirect policy after `configure`
    /// runs. Use git's `http.followRedirects` setting instead: by default only the first request
    /// is redirected, which is the unauthenticated request for the remote's refs. No redirect is
    /// followed if `protocol.allow` forbids it for a URL the remote chooses, as `user` does.
    ///
    /// With several push URLs, `configure` is called for each.
    ///
    /// Headers added here (with `default_headers`) are also sent after a redirect to another
    /// host: reqwest removes only `Authorization`, `Cookie`, `Proxy-Authorization` and
    /// `WWW-Authenticate` there. Do not put credentials in them.
    pub fn with_http_client(mut self, configure: Box<ConfigureClientFn>) -> Self {
        self.configure_client = Some(configure);
        self
    }

    /// Ask the remote not to send progress messages.
    pub fn quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        self
    }

    /// Apply all updates or none.
    ///
    /// If the remote does not support atomic pushes and there is something to send,
    /// [`Prepare::execute()`] fails before sending. If an update is rejected before sending,
    /// nothing is sent and the other updates that would have been sent are rejected with
    /// [`Rejection::AtomicPushFailed`].
    pub fn atomic(mut self, atomic: bool) -> Self {
        self.atomic = atomic;
        self
    }

    /// Send `options` to the remote, where hooks can read them.
    ///
    /// Options must not contain newlines nor be longer than 65516 bytes. If options are given, the
    /// remote does not accept them and there is something to send, [`Prepare::execute()`] fails
    /// before sending.
    pub fn push_options(mut self, options: impl IntoIterator<Item = impl Into<BString>>) -> Self {
        self.push_options = options.into_iter().map(Into::into).collect();
        self
    }

    /// Connect to each push URL in turn and send the updates.
    ///
    /// Updates a remote refuses are reported in [`Outcome`]. If the push to any URL fails in
    /// another way (connection, authentication, protocol, local repository errors), so that the
    /// result of an update may be unknown, [`Failure`] is returned, with the results of every URL.
    ///
    /// As in git, a failure before the remote's refs were received stops the push: the URLs after
    /// it are not tried ([`Failure::not_tried`]), and what was pushed before remains. After later
    /// failures and refused updates, the push continues with the next URL. (git also continues
    /// after a server that answers with the "dumb" HTTP protocol.)
    ///
    /// Remote-tracking refs are updated after each URL, for the updates that are [`Status::Ok`] or
    /// [`Status::UpToDate`], also if sending others failed.
    pub fn execute(
        self,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Failure> {
        let Prepare {
            repo,
            to,
            updates,
            credentials,
            configure_client,
            quiet,
            atomic,
            push_options,
        } = self;
        let interrupted = || should_interrupt.load(Ordering::Relaxed);
        let updates = validate(repo, updates, &push_options).map_err(Failure::before_connecting)?;
        let Plan { targets, tracking } =
            plan(repo, &to, &updates).map_err(Failure::before_connecting)?;
        if interrupted() {
            return Err(Failure::before_connecting(Error::Interrupted));
        }

        let mut authenticate = credentials.into_fn(repo);
        let configure_client = configure_client.map(|configure| Arc::new(Mutex::new(configure)));
        let push = Push {
            repo,
            updates: &updates,
            tracking: tracking.as_ref(),
            options: Options {
                quiet,
                atomic,
                push_options: &push_options,
            },
        };
        let mut destinations = Vec::with_capacity(targets.len());
        let mut not_tried = Vec::new();
        let mut error: Option<Arc<Error>> = None;
        let mut targets = targets.into_iter();
        for target in targets.by_ref() {
            if !destinations.is_empty() && interrupted() {
                error.get_or_insert_with(|| Arc::new(Error::Interrupted));
                not_tried.push(target.written);
                break;
            }
            let (destination, next) = push.to(
                target,
                &mut authenticate,
                configure_client.clone(),
                progress,
                should_interrupt,
            );
            if error.is_none() {
                error.clone_from(&destination.error);
            }
            destinations.push(destination);
            if next == Next::Stop {
                break;
            }
        }
        not_tried.extend(targets.map(|target| target.written));
        match error {
            Some(error) => Err(Failure {
                error,
                destinations,
                not_tried,
            }),
            None => Ok(Outcome { destinations }),
        }
    }
}

/// Where a push goes.
struct Plan {
    targets: Vec<Target>,
    /// The remote whose remote-tracking refs are updated.
    tracking: Option<remote_config::Remote>,
}

/// One URL to push to.
struct Target {
    /// The URL as rewritten, before gix normalizes it.
    written: BString,
    url: gix::Url,
    options: http::Options,
}

/// Find where to push to, and fail for everything that can be known before connecting.
fn plan(repo: &gix::Repository, to: &To, updates: &[Update]) -> Result<Plan, Error> {
    if repo.git_dir_trust() != gix::sec::Trust::Full {
        return Err(Error::Unsupported(
            "a repository that gix does not fully trust, such as one owned by another user that \
             safe.directory does not list, where git refuses to work"
                .into(),
        ));
    }
    let snapshot = repo.config_snapshot();
    let config = snapshot.plumbing();
    if config.string("extensions.compatObjectFormat").is_some() {
        return Err(Error::Unsupported(
            "repositories with extensions.compatObjectFormat".into(),
        ));
    }
    let remotes = Remotes::from_config(config, repo.object_hash()).map_err(Error::Unsupported)?;
    remote_config::check_http(config).map_err(Error::boxed(Error::Configure))?;

    let (urls, fetch_urls, remote_name, tracking) = match to {
        To::Remote(name) => {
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
            if remote.mirror {
                return Err(Error::Unsupported(format!(
                    "remote.{shown}.mirror, with which git refuses to push given refs"
                )));
            }
            (
                remotes.push_urls(remote),
                remotes.fetch_urls(remote),
                Some(name),
                Some(remote),
            )
        }
        To::Url(url) => {
            let url = url.as_bstr();
            let push_url = remotes.push_url_of(url);
            let tracking = if is_remote_name(repo, &remotes, url) {
                None
            } else {
                remotes.only_remote_pushing_to(push_url.as_bstr())
            };
            (
                vec![push_url],
                vec![remotes.instead_of(url)],
                None,
                tracking,
            )
        }
    };
    if urls.is_empty() {
        return Err(Error::NoPushUrl);
    }
    remote_config::check_credentials_in_urls(config, &fetch_urls).map_err(Error::Unsupported)?;
    let several = urls.len() > 1;
    let targets = urls
        .into_iter()
        .map(|url| target(repo, config, url, remote_name))
        .collect::<Result<Vec<_>, _>>()?;

    for new in updates.iter().filter_map(|update| update.local) {
        if !repo.has_object(new) {
            return Err(Error::LocalObjectMissing(new));
        }
    }
    if several {
        // With one URL, values are checked only where they are sent: one that the remote already
        // has, or that needs to be forced, has a result without sending.
        let stored = without_replacements(repo);
        for new in updates.iter().filter_map(|update| update.local) {
            commit_to_push(&stored, new)?;
        }
    }
    Ok(Plan {
        targets,
        tracking: tracking.cloned(),
    })
}

/// Whether git would take `url` for the name of a remote: one in the configuration, or a file of
/// the older formats below `.git`.
fn is_remote_name(repo: &gix::Repository, remotes: &Remotes, url: &BStr) -> bool {
    if remotes.find(url).is_some() {
        return true;
    }
    let is_separator = |byte: &u8| *byte == b'/' || (cfg!(windows) && *byte == b'\\');
    if url.is_empty() || url == "." || url == ".." || url.iter().any(is_separator) {
        return false;
    }
    let Ok(name) = gix::path::from_bstr(url) else {
        return false;
    };
    ["remotes", "branches"]
        .iter()
        .any(|dir| repo.common_dir().join(dir).join(&name).exists())
}

/// Read and check what a push to `written` needs.
fn target(
    repo: &gix::Repository,
    config: &gix::config::File,
    written: BString,
    remote_name: Option<&BStr>,
) -> Result<Target, Error> {
    use gix::url::Scheme;

    // The error of gix has the whole URL in it, with any password.
    let url = gix::url::parse(written.as_bstr())
        .map_err(|_| Error::Unsupported("a push URL that gix cannot read".into()))?;
    let reachable: &[&str] = match url.scheme {
        Scheme::Https => &["https"],
        // A redirect may lead from http to https, but not back.
        Scheme::Http => &["http", "https"],
        _ => {
            return Err(Error::Unsupported(format!(
                "pushing over the {} protocol",
                url.scheme
            )));
        }
    };
    // reqwest would send a user name or password from the URL as Basic credentials by itself,
    // on some requests only and also over plain http.
    if url.user().is_some() || url.password().is_some() {
        return Err(Error::Unsupported("credentials in the URL".into()));
    }
    let is_allowed = |scheme: &str, redirected| {
        remote_config::is_protocol_allowed(config, scheme, redirected)
            .map_err(Error::boxed(Error::Configure))
    };
    if !is_allowed(url.scheme.as_str(), false)? {
        return Err(Error::Unsupported(format!(
            "pushing over {}, which the configuration or GIT_ALLOW_PROTOCOL forbids",
            url.scheme
        )));
    }
    let mut options = match repo
        .transport_options(url.to_bstring().as_bstr(), remote_name)
        // The error of gix has the value in it, such as a proxy URL with its password.
        .map_err(|_| Error::Configure("an http or proxy setting that gix cannot read".into()))?
    {
        Some(options) => match options.downcast::<http::Options>() {
            Ok(options) => *options,
            Err(_) => http::Options::default(),
        },
        None => http::Options::default(),
    };
    // Where a redirect leads cannot be checked as it is followed, so none is followed if one of
    // the protocols it may lead to is not allowed.
    for scheme in reachable {
        if !is_allowed(scheme, true)? {
            options.follow_redirects = http::options::FollowRedirects::None;
        }
    }
    Ok(Target {
        written,
        url,
        options,
    })
}

/// Whether the push goes on to the next URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    Continue,
    Stop,
}

/// What is pushed to each URL.
struct Push<'a> {
    repo: &'a gix::Repository,
    updates: &'a [Update],
    tracking: Option<&'a remote_config::Remote>,
    options: Options<'a>,
}

/// A connection over which the remote sent its refs.
struct Connection {
    transport: Box<dyn Transport + Send>,
    version: Protocol,
    advertised: Vec<gix::protocol::handshake::Ref>,
    capabilities: gix::protocol::transport::client::Capabilities,
}

/// What to do with each update at one URL.
struct Decision {
    refs: Vec<AdvertisedRef>,
    /// The value of each ref on the remote.
    olds: Vec<Option<gix::ObjectId>>,
    /// The status of each update that has one without sending it.
    statuses: Vec<Option<Status>>,
    /// The updates in the order in which git sends them and writes their remote-tracking refs.
    order: Vec<usize>,
}

type SharedConfigureClientFn = Arc<Mutex<Box<ConfigureClientFn>>>;

impl Push<'_> {
    /// Push to `target` and update the remote-tracking refs.
    fn to(
        &self,
        target: Target,
        authenticate: &mut gix::remote::AuthenticateFn<'static>,
        configure_client: Option<SharedConfigureClientFn>,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> (Destination, Next) {
        let Target {
            written: url,
            url: parsed,
            options,
        } = target;
        let failed = |url, error| Destination {
            url,
            updates: Vec::new(),
            error: Some(Arc::new(error)),
        };
        let connection = match connect(&parsed, options, authenticate, configure_client, progress) {
            Ok(connection) => connection,
            Err(error) => return (failed(url, error), Next::Stop),
        };
        let decision = match self.decide(&connection) {
            Ok(decision) => decision,
            Err(error) => return (failed(url, error), Next::Continue),
        };
        let (statuses, error) = self.send(connection, &decision, progress, should_interrupt);
        let destination = Destination {
            url,
            updates: self.update_tracking_refs(&decision.order, statuses),
            error: error.map(Arc::new),
        };
        (destination, Next::Continue)
    }

    /// Decide for each update whether to send it.
    fn decide(&self, connection: &Connection) -> Result<Decision, Error> {
        if connection.version == Protocol::V2 {
            return Err(Error::Protocol(
                "the remote answered receive-pack with protocol v2, which defines no push".into(),
            ));
        }
        let capabilities = &connection.capabilities;
        check_object_format(self.repo.object_hash(), capabilities)?;
        let refs = advertised_refs(&connection.advertised);
        let delete_refs = capabilities.contains("delete-refs");
        let olds: Vec<Option<gix::ObjectId>> = self
            .updates
            .iter()
            .map(|update| {
                refs.iter()
                    .find(|r| r.name.as_bstr() == update.remote_ref.as_bstr())
                    .map(|r| r.target)
            })
            .collect();
        let mut statuses = Vec::with_capacity(self.updates.len());
        for (update, old) in self.updates.iter().zip(&olds) {
            statuses.push(decide(self.repo, update, *old, delete_refs)?);
        }
        if self.options.atomic
            && statuses
                .iter()
                .any(|status| matches!(status, Some(Status::Rejected(_))))
        {
            for status in statuses.iter_mut().filter(|status| status.is_none()) {
                *status = Some(Status::Rejected(Rejection::AtomicPushFailed));
            }
        }

        // Like git, commands are sent, and remote-tracking refs written, for the refs the remote
        // advertised in the order it advertised them, then for new refs in the order given.
        let mut order: Vec<usize> = (0..self.updates.len()).collect();
        order.sort_by_key(|&index| {
            refs.iter()
                .position(|r| r.name.as_bstr() == self.updates[index].remote_ref.as_bstr())
                .map_or((1, index), |position| (0, position))
        });
        Ok(Decision {
            refs,
            olds,
            statuses,
            order,
        })
    }

    /// Send the updates that have no status yet. Returns the status of every update, and why
    /// sending failed, if it did.
    fn send(
        &self,
        connection: Connection,
        decision: &Decision,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> (Vec<Status>, Option<Error>) {
        let commands: Vec<Command<'_>> = decision
            .order
            .iter()
            .filter(|&&index| decision.statuses[index].is_none())
            .map(|&index| Command {
                old: decision.olds[index],
                new: self.updates[index].local,
                remote_ref: &self.updates[index].remote_ref,
            })
            .collect();
        let (reported, error) = if commands.is_empty() {
            (Vec::new(), None)
        } else {
            match send(
                self.repo,
                connection,
                &decision.refs,
                &commands,
                &self.options,
                progress,
                should_interrupt,
            ) {
                Ok(report) => (report.refs, report.unpack.err().map(Error::RemoteUnpack)),
                Err(error) => (Vec::new(), Some(error)),
            }
        };
        let statuses = decision
            .statuses
            .iter()
            .zip(self.updates)
            .map(|(status, update)| match status {
                Some(status) => status.clone(),
                None => match reported_status(&reported, &update.remote_ref) {
                    Some(status) => status,
                    None if error.is_some() => Status::Failed,
                    None => Status::Rejected(Rejection::NotReported),
                },
            })
            .collect();
        (statuses, error)
    }

    /// Update the remote-tracking refs of the updates the remote has, in `order`.
    fn update_tracking_refs(&self, order: &[usize], statuses: Vec<Status>) -> Vec<RefOutcome> {
        let mut outcomes: Vec<RefOutcome> = self
            .updates
            .iter()
            .zip(statuses)
            .map(|(update, status)| RefOutcome {
                remote_ref: update.remote_ref.clone(),
                status,
                tracking_ref_error: None,
            })
            .collect();
        for &index in order {
            let outcome = &mut outcomes[index];
            if !matches!(outcome.status, Status::Ok | Status::UpToDate) {
                continue;
            }
            let Some(name) = self
                .tracking
                .and_then(|remote| remote.tracking_ref(outcome.remote_ref.as_bstr()))
            else {
                continue;
            };
            outcome.tracking_ref_error = match self.updates[index].local {
                Some(new) => tracking::update(self.repo, name.as_bstr(), new),
                None => tracking::delete(self.repo, name.as_bstr()),
            }
            .err()
            .map(Arc::new);
        }
        outcomes
    }
}

/// Connect to `url` and receive the remote's refs.
fn connect(
    url: &gix::Url,
    options: http::Options,
    authenticate: &mut gix::remote::AuthenticateFn<'static>,
    configure_client: Option<SharedConfigureClientFn>,
    progress: &mut dyn gix::DynNestedProgress,
) -> Result<Connection, Error> {
    let mut transport = gix::protocol::transport::client::blocking_io::connect::connect(
        url.clone(),
        gix::protocol::transport::client::blocking_io::connect::Options {
            version: Protocol::V1,
            ..Default::default()
        },
    )
    .map_err(Error::boxed(Error::Connect))?;
    configure_transport(&mut *transport, options, configure_client)?;

    let mut auth_failed = false;
    let mut redirected_userinfo = false;
    let mut handshake_progress = progress.add_child("handshake".into());
    let handshake = gix::protocol::handshake(
        &mut transport,
        Service::ReceivePack,
        |action: gix::credentials::helper::Action| -> gix::Result<_> {
            use gix::credentials::helper::Action;
            match action {
                Action::Get(ref context) => match credentials_target(url, context) {
                    CredentialsTarget::Allowed => {
                        authenticate(action).inspect_err(|_| auth_failed = true)
                    }
                    CredentialsTarget::Userinfo => {
                        redirected_userinfo = true;
                        Err(gix::error::message(REDIRECT_USERINFO).validation_error())
                    }
                    CredentialsTarget::Refused(reason) => {
                        auth_failed = true;
                        Err(gix::error::unauthenticated(reason).unauthenticated_error())
                    }
                },
                // Like git, do not fail the push because storing or erasing credentials failed.
                Action::Store(_) | Action::Erase(_) => Ok(authenticate(action).ok().flatten()),
            }
        },
        Vec::new(),
        &mut handshake_progress,
    )
    .map_err(|err| {
        if redirected_userinfo {
            Error::Unsupported(REDIRECT_USERINFO.into())
        } else if auth_failed || err.is_unauthenticated() {
            Error::Authentication(err.into())
        } else {
            Error::Handshake(err.into())
        }
    })?;
    // After a redirect, gix sends later requests to the new location. reqwest would turn a
    // user name or password in it into Basic credentials on the receive-pack POST.
    if gix::url::parse(transport.to_url().as_ref())
        .is_ok_and(|url| url.user().is_some() || url.password().is_some())
    {
        return Err(Error::Unsupported(REDIRECT_USERINFO.into()));
    }
    Ok(Connection {
        transport,
        version: handshake.server_protocol_version,
        advertised: handshake.refs.unwrap_or_default(),
        capabilities: handshake.capabilities,
    })
}

/// Fail unless the remote's repository uses the object format `local`.
fn check_object_format(
    local: gix::hash::Kind,
    capabilities: &gix::protocol::transport::client::Capabilities,
) -> Result<(), Error> {
    let remote = match capabilities
        .capability("object-format")
        .and_then(|c| c.value().map(|v| v.to_owned()))
    {
        Some(value) => value
            .to_str()
            .ok()
            .and_then(|v| v.parse::<gix::hash::Kind>().ok())
            .ok_or_else(|| {
                Error::Protocol(format!("unknown object format advertised: {value:?}"))
            })?,
        None => gix::hash::Kind::Sha1,
    };
    if remote != local {
        return Err(Error::ObjectFormatMismatch { local, remote });
    }
    Ok(())
}

const REDIRECT_USERINFO: &str = "credentials in the URL a redirect led to";

/// Whether credentials may be requested for, and sent to, the URL of a `Get` action.
enum CredentialsTarget {
    Allowed,
    /// The URL carries a user name or password, which a redirect put there.
    Userinfo,
    Refused(&'static str),
}

fn credentials_target(
    push_url: &gix::Url,
    context: &gix::credentials::protocol::Context,
) -> CredentialsTarget {
    let Some(target) = context
        .url
        .clone()
        .or_else(|| context.to_url())
        .and_then(|url| gix::url::parse(url.as_bstr()).ok())
    else {
        return CredentialsTarget::Refused("the credential request has no URL");
    };
    if target.user().is_some() || target.password().is_some() {
        return CredentialsTarget::Userinfo;
    }
    if target.scheme != gix::url::Scheme::Https {
        return CredentialsTarget::Refused("credentials are not sent over plain http");
    }
    if !same_authority(push_url, &target) {
        return CredentialsTarget::Refused(
            "credentials are not sent to a host or port other than the push URL's",
        );
    }
    CredentialsTarget::Allowed
}

/// Whether `target` is the host and port of `push_url`, allowing an upgrade from http to https
/// on the same port or from port 80 to 443.
///
/// This is the rule gix-transport applies to keep credentials after a redirect
/// (`can_reuse_credentials`), which is not public.
fn same_authority(push_url: &gix::Url, target: &gix::Url) -> bool {
    use gix::url::Scheme;
    if push_url.host() != target.host() {
        return false;
    }
    let (push_port, target_port) = (push_url.port_or_default(), target.port_or_default());
    if push_url.scheme == target.scheme {
        return push_port == target_port;
    }
    push_url.scheme == Scheme::Http
        && target.scheme == Scheme::Https
        && (push_port == target_port || (push_port, target_port) == (Some(80), Some(443)))
}

/// The largest payload of a packet line, which bounds the length of a push option.
const MAX_PACKET_DATA: usize = 65516;

/// Check the updates and push options before connecting, and normalize the expectations.
fn validate(
    repo: &gix::Repository,
    updates: Vec<Update>,
    push_options: &[BString],
) -> Result<Vec<Update>, Error> {
    if updates.is_empty() {
        return Err(Error::InvalidUpdate(
            "a push needs at least one update".into(),
        ));
    }
    let mut names = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(updates.len());
    for mut update in updates {
        if !update.remote_ref.as_bstr().starts_with(b"refs/") {
            return Err(Error::InvalidRefName(update.remote_ref));
        }
        if !names.insert(update.remote_ref.clone()) {
            return Err(Error::InvalidUpdate(format!(
                "more than one update for {}",
                update.remote_ref.as_bstr()
            )));
        }
        update.expect = match update.expect {
            Expect::Exactly(expected) if expected.kind() != repo.object_hash() => {
                return Err(Error::InvalidUpdate(format!(
                    "the expected value {expected} is not a {} object id",
                    repo.object_hash()
                )));
            }
            // Like git's `--force-with-lease=<ref>:<null id>`.
            Expect::Exactly(expected) if expected.is_null() => Expect::Absent,
            expect => expect,
        };
        out.push(update);
    }
    for option in push_options {
        if option.contains(&b'\n') {
            return Err(Error::InvalidUpdate(format!(
                "the push option {option:?} contains a newline"
            )));
        }
        if option.len() > MAX_PACKET_DATA {
            return Err(Error::InvalidUpdate(format!(
                "a push option is longer than {MAX_PACKET_DATA} bytes"
            )));
        }
    }
    Ok(out)
}

/// Decide what to do with `update` given the remote's value `old`: `None` to send it, or the
/// status it gets without sending.
///
/// The checks and their order follow git's `set_ref_status_for_push()` and `send_pack()`.
fn decide(
    repo: &gix::Repository,
    update: &Update,
    old: Option<gix::ObjectId>,
    delete_refs: bool,
) -> Result<Option<Status>, Error> {
    let rejected = |reason| Ok(Some(Status::Rejected(reason)));
    let stale = match &update.expect {
        Expect::Absent => old.is_some(),
        Expect::Exactly(expected) => old != Some(*expected),
        Expect::FastForward | Expect::Force => false,
    };
    let Some(new) = update.local else {
        // Deletions are only subject to the lease, then to whether the remote accepts them, as
        // in git over HTTP.
        if stale {
            return rejected(Rejection::Stale);
        }
        if !delete_refs {
            return rejected(Rejection::DeletesNotSupported);
        }
        return Ok(None);
    };
    if old == Some(new) {
        return Ok(Some(Status::UpToDate));
    }
    if stale {
        return rejected(Rejection::Stale);
    }
    // A forced update, or one whose expected value matched, skips the remaining checks.
    if matches!(update.expect, Expect::Force | Expect::Exactly(_)) {
        return Ok(None);
    }
    let Some(old) = old else {
        return Ok(None);
    };
    if update.remote_ref.as_bstr().starts_with(b"refs/tags/") {
        return rejected(Rejection::AlreadyExists);
    }
    if !repo.has_object(old) {
        return rejected(Rejection::FetchFirst);
    }
    let (Some(old_commit), Some(new_commit)) = (
        objects::peel_to_commit(repo, old)?,
        objects::peel_to_commit(repo, new)?,
    ) else {
        return rejected(Rejection::NeedsForce);
    };
    if !is_ancestor(repo, old_commit, new_commit)? {
        return rejected(Rejection::NonFastForward);
    }
    Ok(None)
}

/// The status the remote reported for `remote_ref`.
///
/// As in git, the last status for a ref counts.
fn reported_status(
    reported: &[(BString, Result<(), String>)],
    remote_ref: &gix::refs::FullName,
) -> Option<Status> {
    let (_, result) = reported
        .iter()
        .rev()
        .find(|(name, _)| name.as_bstr() == remote_ref.as_bstr())?;
    Some(match result {
        Ok(()) => Status::Ok,
        Err(reason) => Status::Rejected(Rejection::Remote(reason.clone())),
    })
}

/// An update command to send.
struct Command<'a> {
    old: Option<gix::ObjectId>,
    new: Option<gix::ObjectId>,
    remote_ref: &'a gix::refs::FullName,
}

/// What the user configured for the request.
struct Options<'a> {
    quiet: bool,
    atomic: bool,
    push_options: &'a [BString],
}

/// Send `commands`, with the pack and push options they need, and read the remote's report.
fn send(
    repo: &gix::Repository,
    connection: Connection,
    refs: &[AdvertisedRef],
    commands: &[Command<'_>],
    options: &Options<'_>,
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<report::Report, Error> {
    let Connection {
        mut transport,
        advertised,
        capabilities,
        ..
    } = connection;
    // Like git over HTTP, these are only checked when there is something to send, and atomic is
    // checked first.
    if options.atomic && !capabilities.contains("atomic") {
        return Err(Error::MissingCapability("atomic"));
    }
    if !options.push_options.is_empty() && !capabilities.contains("push-options") {
        return Err(Error::MissingCapability("push-options"));
    }
    let report_status = if capabilities.contains("report-status-v2") {
        "report-status-v2"
    } else if capabilities.contains("report-status") {
        "report-status"
    } else {
        return Err(Error::MissingCapability("report-status"));
    };
    let side_band = capabilities.contains("side-band-64k");
    let ofs_delta = capabilities.contains("ofs-delta");
    let mut requested = vec![report_status.to_owned()];
    if side_band {
        requested.push("side-band-64k".into());
    }
    if ofs_delta {
        requested.push("ofs-delta".into());
    }
    if options.quiet && capabilities.contains("quiet") {
        requested.push("quiet".into());
    }
    if options.atomic {
        requested.push("atomic".into());
    }
    if !options.push_options.is_empty() {
        requested.push("push-options".into());
    }
    if capabilities.contains("object-format") {
        requested.push(format!("object-format={}", repo.object_hash()));
    }
    requested.push(format!("agent=gitperoxide/{}", env!("CARGO_PKG_VERSION")));

    // The remote reads a pack unless every command is a deletion.
    let needs_pack = commands.iter().any(|command| command.new.is_some());
    let to_send = if needs_pack {
        let haves: Vec<gix::ObjectId> = refs
            .iter()
            .flat_map(|r| std::iter::once(r.target).chain(r.peeled))
            .chain(advertised_alternates(&advertised))
            .filter(|id| repo.has_object(*id))
            .collect();
        let stored = without_replacements(repo);
        let mut to_send = Vec::new();
        let mut tips = Vec::new();
        for new in commands.iter().filter_map(|command| command.new) {
            let (tags, commit) = commit_to_push(&stored, new)?;
            for tag in tags {
                if !to_send.contains(&tag) {
                    to_send.push(tag);
                }
            }
            tips.push(commit);
        }
        to_send.extend(objects::to_send(&stored, &tips, &haves, should_interrupt)?);
        to_send
    } else {
        Vec::new()
    };

    if should_interrupt.load(Ordering::Relaxed) {
        return Err(Error::Interrupted);
    }

    let null = gix::ObjectId::null(repo.object_hash());
    let mut writer = transport
        .request(WriteMode::Binary, MessageKind::Flush, false)
        .map_err(Error::boxed(Error::Transport))?;
    for (index, command) in commands.iter().enumerate() {
        use std::io::Write;
        let mut line = BString::from(format!(
            "{} {} {}",
            command.old.unwrap_or(null),
            command.new.unwrap_or(null),
            command.remote_ref.as_bstr()
        ));
        if index == 0 {
            line.push(0);
            line.extend_from_slice(requested.join(" ").as_bytes());
        }
        writer.write_all(&line).map_err(Error::Io)?;
    }
    writer
        .write_message(MessageKind::Flush)
        .map_err(Error::Io)?;
    let (mut body, mut response) = writer.into_parts();
    if !options.push_options.is_empty() {
        // Written as packet lines directly: gix's packet line writer cannot write an empty line.
        for option in options.push_options {
            body.write_all(format!("{:04x}", option.len() + 4).as_bytes())
                .map_err(Error::Io)?;
            body.write_all(option).map_err(Error::Io)?;
        }
        body.write_all(b"0000").map_err(Error::Io)?;
    }
    if needs_pack {
        pack::write(
            repo,
            to_send,
            ofs_delta,
            &mut body,
            progress,
            should_interrupt,
        )?;
    }
    drop(body);

    let report = report::read(&mut response, side_band, progress).map_err(|err| match err {
        // The remote asked for credentials only now; the handshake is the only place where gix
        // obtains them.
        Error::Io(err) if requires_authentication(&err) => Error::Authentication(err.into()),
        err => err,
    })?;
    drop(response);
    Ok(report)
}

/// `repo` with objects read as they are stored: as in git, replacements (`refs/replace/`) apply to
/// the fast-forward check, but objects are selected and packed as they are stored.
fn without_replacements(repo: &gix::Repository) -> gix::Repository {
    let mut stored = repo.clone();
    stored.objects.ignore_replacements = true;
    stored
}

/// The commit `new` leads to, and the tags on the way.
fn commit_to_push(
    stored: &gix::Repository,
    new: gix::ObjectId,
) -> Result<(Vec<gix::ObjectId>, gix::ObjectId), Error> {
    let (tags, commit) = objects::tag_chain(stored, new)?;
    let commit = commit.ok_or_else(|| {
        Error::Unsupported(
            "pushing an object that is neither a commit nor a tag pointing to one".into(),
        )
    })?;
    Ok((tags, commit))
}

/// Whether `err` comes from a 401 answer, which gix-transport reports as `PermissionDenied`,
/// possibly wrapped in other I/O errors.
fn requires_authentication(err: &std::io::Error) -> bool {
    use gix::protocol::transport::client::AuthenticationRequired;
    let mut next: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(err) = next {
        if err.is::<AuthenticationRequired>() {
            return true;
        }
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::PermissionDenied {
                return true;
            }
            if let Some(inner) = io.get_ref() {
                next = Some(inner);
                continue;
            }
        }
        next = err.source();
    }
    false
}

/// Where credentials come from.
enum Credentials {
    None,
    Callback(gix::remote::AuthenticateFn<'static>),
    Helpers,
}

impl Credentials {
    fn into_fn(self, repo: &gix::Repository) -> gix::remote::AuthenticateFn<'static> {
        match self {
            Credentials::None => Box::new(|_action| Ok(None)),
            Credentials::Callback(authenticate) => authenticate,
            Credentials::Helpers => configured_helpers(repo.clone()),
        }
    }
}

/// Run the credential helpers configured for the URL of each `Get` action, never prompting.
///
/// This follows gix's default for fetches, which selects the helpers by the URL the request
/// went to, but disables the terminal and askpass prompts.
fn configured_helpers(repo: gix::Repository) -> gix::remote::AuthenticateFn<'static> {
    use gix::credentials::helper::{Action, Cascade};
    let mut cascade: Option<Cascade> = None;
    let no_prompt = gix::prompt::Options {
        askpass: None,
        mode: gix::prompt::Mode::Disable,
    };
    Box::new(move |action| {
        if let Action::Get(context) = &action {
            let url = context
                .url
                .clone()
                .or_else(|| context.to_url())
                .ok_or_else(|| {
                    gix::error::message("the credential request has no URL").validation_error()
                })?;
            let url = gix::url::parse(url.as_bstr())?;
            let (helpers, _, _) = repo.config_snapshot().credential_helpers(url)?;
            cascade = Some(helpers);
        }
        match cascade.as_mut() {
            Some(cascade) => cascade.invoke(action, no_prompt.clone()),
            None => Ok(None),
        }
    })
}

struct AdvertisedRef {
    name: BString,
    target: gix::ObjectId,
    peeled: Option<gix::ObjectId>,
}

/// The refs the remote advertised, without `.have` lines (objects from the remote's alternates).
fn advertised_refs(refs: &[gix::protocol::handshake::Ref]) -> Vec<AdvertisedRef> {
    use gix::protocol::handshake::Ref;
    refs.iter()
        .filter_map(|r| match r {
            Ref::Peeled {
                full_ref_name,
                tag,
                object,
            } => Some(AdvertisedRef {
                name: full_ref_name.clone(),
                target: *tag,
                peeled: Some(*object),
            }),
            Ref::Direct {
                full_ref_name,
                object,
            } => Some(AdvertisedRef {
                name: full_ref_name.clone(),
                target: *object,
                peeled: None,
            }),
            Ref::Symbolic {
                full_ref_name,
                object,
                tag,
                ..
            } => Some(AdvertisedRef {
                name: full_ref_name.clone(),
                target: tag.unwrap_or(*object),
                peeled: tag.map(|_| *object),
            }),
            Ref::Unborn { .. } => None,
        })
        .filter(|r| r.name != ".have")
        .collect()
}

/// Objects the remote has through its alternates, advertised as `.have` lines.
fn advertised_alternates(
    refs: &[gix::protocol::handshake::Ref],
) -> impl Iterator<Item = gix::ObjectId> + '_ {
    use gix::protocol::handshake::Ref;
    refs.iter().filter_map(|r| match r {
        Ref::Direct {
            full_ref_name,
            object,
        } if full_ref_name == ".have" => Some(*object),
        _ => None,
    })
}

fn is_ancestor(
    repo: &gix::Repository,
    ancestor: gix::ObjectId,
    descendant: gix::ObjectId,
) -> Result<bool, Error> {
    match repo.merge_base(ancestor, descendant) {
        Ok(base) => Ok(base.map(gix::Id::detach) == Some(ancestor)),
        Err(err) => Err(Error::Objects(err.into())),
    }
}

fn configure_transport(
    transport: &mut dyn Transport,
    mut options: http::Options,
    configure_client: Option<SharedConfigureClientFn>,
) -> Result<(), Error> {
    let reqwest_options = http::reqwest::Options {
        configure_client: Some(Box::new(move |builder| {
            let builder = builder.timeout(None);
            match &configure_client {
                Some(configure) => {
                    let mut configure = configure
                        .lock()
                        .map_err(|_| gix::error::message("an earlier call of it panicked"))?;
                    configure(builder)
                }
                None => Ok(builder),
            }
        })),
        configure_request: None,
    };
    options.backend = Some(Arc::new(Mutex::new(reqwest_options)));
    transport
        .configure(&options)
        .map_err(Error::boxed(Error::Configure))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_go_only_to_the_push_urls_authority() {
        let url = |u: &str| gix::url::parse(u).expect("valid URL");
        let cases = [
            ("https://h/a.git", "https://h/a.git", true),
            ("https://h/a.git", "https://h/b.git", true),
            ("https://h/a.git", "https://h:443/b.git", true),
            ("https://h:8443/a.git", "https://h:8443/b.git", true),
            ("https://h/a.git", "https://other/a.git", false),
            ("https://h/a.git", "https://h:8443/a.git", false),
            ("http://h/a.git", "https://h/a.git", true),
            ("http://h:8080/a.git", "https://h:8080/a.git", true),
            ("http://h/a.git", "https://h:8443/a.git", false),
            ("http://h/a.git", "https://other/a.git", false),
            ("https://h/a.git", "http://h/a.git", false),
        ];
        for (push, target, expected) in cases {
            assert_eq!(
                same_authority(&url(push), &url(target)),
                expected,
                "{push} -> {target}"
            );
        }
    }

    #[test]
    fn credentials_target_checks_scheme_userinfo_and_authority() {
        let push = gix::url::parse("http://h/a.git").expect("valid URL");
        let context = |u: &str| gix::credentials::protocol::Context {
            url: Some(u.into()),
            ..Default::default()
        };
        assert!(matches!(
            credentials_target(&push, &context("https://h/b.git")),
            CredentialsTarget::Allowed
        ));
        assert!(matches!(
            credentials_target(&push, &context("http://h/a.git")),
            CredentialsTarget::Refused(_)
        ));
        assert!(matches!(
            credentials_target(&push, &context("https://other/a.git")),
            CredentialsTarget::Refused(_)
        ));
        assert!(matches!(
            credentials_target(&push, &context("https://u:p@h/b.git")),
            CredentialsTarget::Userinfo
        ));
        assert!(matches!(
            credentials_target(&push, &context("https://u@other/b.git")),
            CredentialsTarget::Userinfo
        ));
    }

    #[test]
    fn reported_status_uses_the_last_status_and_finds_no_missing_ones() {
        let name = |n: &str| gix::refs::FullName::try_from(n).expect("valid ref name");
        let reported = vec![
            (BString::from("refs/heads/a"), Ok(())),
            (BString::from("refs/heads/a"), Err("dup".to_owned())),
            (BString::from("refs/heads/b"), Ok(())),
        ];
        assert_eq!(
            reported_status(&reported, &name("refs/heads/a")),
            Some(Status::Rejected(Rejection::Remote("dup".into())))
        );
        assert_eq!(
            reported_status(&reported, &name("refs/heads/b")),
            Some(Status::Ok)
        );
        assert_eq!(reported_status(&reported, &name("refs/heads/c")), None);
    }
}

//! A receive-pack client over HTTP(S) (protocol v0/v1).
//!
//! A push sends any number of updates that create, update or delete refs, each under an
//! [`Expect`], optionally atomically and with push options. A new value that leads to neither a
//! commit nor a tag pointing to one is rejected with [`Error::Unsupported`] after the handshake,
//! before any update is sent.

mod error;
mod objects;
mod pack;
mod report;
mod tracking;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gix::bstr::{BString, ByteSlice};
use gix::protocol::transport::client::blocking_io::{Transport, http};
use gix::protocol::transport::client::{MessageKind, WriteMode};
use gix::protocol::transport::{Protocol, Service};
use gix::remote::Direction;

pub use error::Error;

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

/// The result of a push that reached the point of deciding what to send.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Outcome {
    /// One entry per requested update, in the order they were added.
    pub updates: Vec<RefOutcome>,
}

/// Start configuring a push to `remote`.
///
/// The push URL of `remote` is used (`remote.<name>.pushurl` if set, otherwise its URL).
/// If `remote` has a name, remote-tracking refs are updated for refs the remote accepted and for
/// refs that were already up to date.
pub fn prepare(remote: gix::Remote<'_>) -> Prepare<'_> {
    Prepare {
        remote,
        updates: Vec::new(),
        credentials: Credentials::None,
        configure_client: None,
        quiet: false,
        atomic: false,
        push_options: Vec::new(),
    }
}

/// A push that is being configured. Run it with [`Prepare::execute()`].
pub struct Prepare<'repo> {
    remote: gix::Remote<'repo>,
    updates: Vec<Update>,
    credentials: Credentials,
    configure_client: Option<Box<ConfigureClientFn>>,
    quiet: bool,
    atomic: bool,
    push_options: Vec<BString>,
}

impl<'repo> Prepare<'repo> {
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
    /// is redirected, which is the unauthenticated request for the remote's refs.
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

    /// Connect to the remote and send the updates.
    ///
    /// Refs the remote refuses are reported in [`Outcome`]; only failures that prevent knowing
    /// the result (connection, authentication, protocol, local repository errors) are returned
    /// as [`Error`].
    pub fn execute(
        self,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Error> {
        let Prepare {
            remote,
            updates,
            credentials,
            configure_client,
            quiet,
            atomic,
            push_options,
        } = self;
        let repo = remote.repo();
        let updates = validate(repo, updates, &push_options)?;

        if repo
            .config_snapshot()
            .string("extensions.compatObjectFormat")
            .is_some()
        {
            return Err(Error::Unsupported(
                "repositories with extensions.compatObjectFormat".into(),
            ));
        }
        for new in updates.iter().filter_map(|update| update.local) {
            if !repo.has_object(new) {
                return Err(Error::LocalObjectMissing(new));
            }
        }

        let url = remote
            .url(Direction::Push)
            .ok_or(Error::NoPushUrl)?
            .to_owned();
        if !matches!(url.scheme, gix::url::Scheme::Http | gix::url::Scheme::Https) {
            return Err(Error::Unsupported(format!(
                "pushing over the {} protocol",
                url.scheme
            )));
        }

        // reqwest would send a user name or password from the URL as Basic credentials by itself,
        // on some requests only and also over plain http.
        if url.user().is_some() || url.password().is_some() {
            return Err(Error::Unsupported("credentials in the URL".into()));
        }

        let mut transport = gix::protocol::transport::client::blocking_io::connect::connect(
            url.clone(),
            gix::protocol::transport::client::blocking_io::connect::Options {
                version: Protocol::V1,
                ..Default::default()
            },
        )
        .map_err(Error::boxed(Error::Connect))?;
        configure_transport(repo, &remote, &url, &mut *transport, configure_client)?;

        let mut authenticate = credentials.into_fn(repo);
        let mut auth_failed = false;
        let mut redirected_userinfo = false;
        let mut handshake_progress = progress.add_child("handshake".into());
        let handshake = gix::protocol::handshake(
            &mut transport,
            Service::ReceivePack,
            |action: gix::credentials::helper::Action| -> gix::Result<_> {
                use gix::credentials::helper::Action;
                match action {
                    Action::Get(ref context) => match credentials_target(&url, context) {
                        Target::Allowed => authenticate(action).inspect_err(|_| auth_failed = true),
                        Target::Userinfo => {
                            redirected_userinfo = true;
                            Err(gix::error::message(REDIRECT_USERINFO).validation_error())
                        }
                        Target::Refused(reason) => {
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
        if handshake.server_protocol_version == Protocol::V2 {
            return Err(Error::Protocol(
                "the remote answered receive-pack with protocol v2, which defines no push".into(),
            ));
        }
        let advertised = handshake.refs.unwrap_or_default();
        let capabilities = handshake.capabilities;

        let remote_hash = match capabilities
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
        if remote_hash != repo.object_hash() {
            return Err(Error::ObjectFormatMismatch {
                local: repo.object_hash(),
                remote: remote_hash,
            });
        }
        let refs = advertised_refs(&advertised);
        let delete_refs = capabilities.contains("delete-refs");
        let olds: Vec<Option<gix::ObjectId>> = updates
            .iter()
            .map(|update| {
                refs.iter()
                    .find(|r| r.name.as_bstr() == update.remote_ref.as_bstr())
                    .map(|r| r.target)
            })
            .collect();
        let mut decided = Vec::with_capacity(updates.len());
        for (update, old) in updates.iter().zip(&olds) {
            decided.push(decide(repo, update, *old, delete_refs)?);
        }
        if atomic
            && decided
                .iter()
                .any(|status| matches!(status, Some(Status::Rejected(_))))
        {
            for status in decided.iter_mut().filter(|status| status.is_none()) {
                *status = Some(Status::Rejected(Rejection::AtomicPushFailed));
            }
        }

        // Like git, commands are sent, and remote-tracking refs written, for the refs the remote
        // advertised in the order it advertised them, then for new refs in the order given.
        let mut order: Vec<usize> = (0..updates.len()).collect();
        order.sort_by_key(|&index| {
            refs.iter()
                .position(|r| r.name.as_bstr() == updates[index].remote_ref.as_bstr())
                .map_or((1, index), |position| (0, position))
        });
        let to_send: Vec<usize> = order
            .iter()
            .copied()
            .filter(|&index| decided[index].is_none())
            .collect();

        if !to_send.is_empty() {
            // Like git over HTTP, these are only checked when there is something to send, and
            // atomic is checked first.
            if atomic && !capabilities.contains("atomic") {
                return Err(Error::MissingCapability("atomic"));
            }
            if !push_options.is_empty() && !capabilities.contains("push-options") {
                return Err(Error::MissingCapability("push-options"));
            }
            let commands: Vec<Command<'_>> = to_send
                .iter()
                .map(|&index| Command {
                    old: olds[index],
                    new: updates[index].local,
                    remote_ref: &updates[index].remote_ref,
                })
                .collect();
            let report = send(
                repo,
                transport,
                &capabilities,
                &refs,
                &advertised,
                &commands,
                Options {
                    quiet,
                    atomic,
                    push_options: &push_options,
                },
                progress,
                should_interrupt,
            )?;
            for &index in &to_send {
                decided[index] = Some(reported_status(&report.refs, &updates[index].remote_ref));
            }
        }

        let mut outcomes: Vec<Option<RefOutcome>> = vec![None; updates.len()];
        for &index in &order {
            let update = &updates[index];
            let status = decided[index].take().expect("every update has a status");
            let tracking_ref_error = match status {
                Status::Ok | Status::UpToDate => match update.local {
                    Some(new) => tracking::update(&remote, update.remote_ref.as_ref(), new),
                    None => tracking::delete(&remote, update.remote_ref.as_ref()),
                }
                .err()
                .map(Arc::new),
                Status::Rejected(_) => None,
            };
            outcomes[index] = Some(RefOutcome {
                remote_ref: update.remote_ref.clone(),
                status,
                tracking_ref_error,
            });
        }
        Ok(Outcome {
            updates: outcomes
                .into_iter()
                .map(|outcome| outcome.expect("every update has an outcome"))
                .collect(),
        })
    }
}

const REDIRECT_USERINFO: &str = "credentials in the URL a redirect led to";

/// Whether credentials may be requested for, and sent to, the URL of a `Get` action.
enum Target {
    Allowed,
    /// The URL carries a user name or password, which a redirect put there.
    Userinfo,
    Refused(&'static str),
}

fn credentials_target(
    push_url: &gix::Url,
    context: &gix::credentials::protocol::Context,
) -> Target {
    let Some(target) = context
        .url
        .clone()
        .or_else(|| context.to_url())
        .and_then(|url| gix::url::parse(url.as_bstr()).ok())
    else {
        return Target::Refused("the credential request has no URL");
    };
    if target.user().is_some() || target.password().is_some() {
        return Target::Userinfo;
    }
    if target.scheme != gix::url::Scheme::Https {
        return Target::Refused("credentials are not sent over plain http");
    }
    if !same_authority(push_url, &target) {
        return Target::Refused(
            "credentials are not sent to a host or port other than the push URL's",
        );
    }
    Target::Allowed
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
/// As in git, the last status for a ref counts, and a ref without a status is
/// [`Rejection::NotReported`] while the other refs keep theirs.
fn reported_status(
    reported: &[(BString, Result<(), String>)],
    remote_ref: &gix::refs::FullName,
) -> Status {
    match reported
        .iter()
        .rev()
        .find(|(name, _)| name.as_bstr() == remote_ref.as_bstr())
    {
        Some((_, Ok(()))) => Status::Ok,
        Some((_, Err(reason))) => Status::Rejected(Rejection::Remote(reason.clone())),
        None => Status::Rejected(Rejection::NotReported),
    }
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
#[allow(clippy::too_many_arguments)]
fn send(
    repo: &gix::Repository,
    mut transport: Box<dyn Transport + Send>,
    capabilities: &gix::protocol::transport::client::Capabilities,
    refs: &[AdvertisedRef],
    advertised: &[gix::protocol::handshake::Ref],
    commands: &[Command<'_>],
    options: Options<'_>,
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<report::Report, Error> {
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
            .chain(advertised_alternates(advertised))
            .filter(|id| repo.has_object(*id))
            .collect();
        // As in git, replacements (`refs/replace/`) apply to the fast-forward check, but objects
        // are selected and packed as they are stored.
        let mut stored = repo.clone();
        stored.objects.ignore_replacements = true;
        let mut to_send = Vec::new();
        let mut tips = Vec::new();
        for new in commands.iter().filter_map(|command| command.new) {
            let (tags, commit) = objects::tag_chain(&stored, new)?;
            let Some(commit) = commit else {
                return Err(Error::Unsupported(
                    "pushing an object that is neither a commit nor a tag pointing to one".into(),
                ));
            };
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
    if let Err(message) = report.unpack {
        return Err(Error::RemoteUnpack(message));
    }
    Ok(report)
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
    repo: &gix::Repository,
    remote: &gix::Remote<'_>,
    url: &gix::Url,
    transport: &mut dyn Transport,
    configure_client: Option<Box<ConfigureClientFn>>,
) -> Result<(), Error> {
    let url_bytes = url.to_bstring();
    let mut options = match repo
        .transport_options(url_bytes.as_bstr(), remote.name().map(|n| n.as_bstr()))
        .map_err(Error::boxed(Error::Configure))?
    {
        Some(options) => match options.downcast::<http::Options>() {
            Ok(options) => *options,
            Err(_) => http::Options::default(),
        },
        None => http::Options::default(),
    };
    let mut user = configure_client;
    let reqwest_options = http::reqwest::Options {
        configure_client: Some(Box::new(move |builder| {
            let builder = builder.timeout(None);
            match user.as_mut() {
                Some(configure) => configure(builder),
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
            Target::Allowed
        ));
        assert!(matches!(
            credentials_target(&push, &context("http://h/a.git")),
            Target::Refused(_)
        ));
        assert!(matches!(
            credentials_target(&push, &context("https://other/a.git")),
            Target::Refused(_)
        ));
        assert!(matches!(
            credentials_target(&push, &context("https://u:p@h/b.git")),
            Target::Userinfo
        ));
        assert!(matches!(
            credentials_target(&push, &context("https://u@other/b.git")),
            Target::Userinfo
        ));
    }

    #[test]
    fn reported_status_uses_the_last_status_and_flags_missing_ones() {
        let name = |n: &str| gix::refs::FullName::try_from(n).expect("valid ref name");
        let reported = vec![
            (BString::from("refs/heads/a"), Ok(())),
            (BString::from("refs/heads/a"), Err("dup".to_owned())),
            (BString::from("refs/heads/b"), Ok(())),
        ];
        assert_eq!(
            reported_status(&reported, &name("refs/heads/a")),
            Status::Rejected(Rejection::Remote("dup".into()))
        );
        assert_eq!(
            reported_status(&reported, &name("refs/heads/b")),
            Status::Ok
        );
        assert_eq!(
            reported_status(&reported, &name("refs/heads/c")),
            Status::Rejected(Rejection::NotReported)
        );
    }
}

//! A receive-pack client over HTTP(S) (protocol v0/v1).
//!
//! Supported so far: a single fast-forward update of a ref that already exists on the remote.
//! Other kinds of updates (creating or deleting refs, forced updates, several updates at once)
//! are rejected with [`Error::Unsupported`] before anything is sent.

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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// Create the ref if the remote does not have it; otherwise only send the update if it is a
    /// fast-forward from the remote's current value.
    FastForward,
    /// Send the update whatever the remote's current value is.
    Force,
    /// Only send the update if the remote ref currently points to this object.
    Exactly(gix::ObjectId),
    /// Only send the update if the remote does not have the ref.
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
    /// The remote refused the update, with the reason it gave.
    Remote(String),
}

/// The result for one ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// The remote ref now has the requested value.
    Ok,
    /// The remote ref was not changed.
    Rejected(Rejection),
}

/// The result of an [`Update`].
#[derive(Debug, Clone)]
pub struct RefOutcome {
    /// The full name of the ref on the remote.
    pub remote_ref: gix::refs::FullName,
    /// What happened to it.
    pub status: Status,
}

/// The result of a push that reached the point of deciding what to send.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// One entry per requested update, in the order they were added.
    pub updates: Vec<RefOutcome>,
}

/// Start configuring a push to `remote`.
///
/// The push URL of `remote` is used (`remote.<name>.pushurl` if set, otherwise its URL).
/// If `remote` has a name, remote-tracking refs are updated for refs the remote accepted.
pub fn prepare(remote: gix::Remote<'_>) -> Prepare<'_> {
    Prepare {
        remote,
        updates: Vec::new(),
        authenticate: None,
        configure_client: None,
        quiet: false,
    }
}

/// A push that is being configured. Run it with [`Prepare::execute()`].
pub struct Prepare<'repo> {
    remote: gix::Remote<'repo>,
    updates: Vec<Update>,
    authenticate: Option<gix::remote::AuthenticateFn<'static>>,
    configure_client: Option<Box<ConfigureClientFn>>,
    quiet: bool,
}

impl<'repo> Prepare<'repo> {
    /// Add an update to send.
    pub fn update(mut self, update: Update) -> Self {
        self.updates.push(update);
        self
    }

    /// Use `authenticate` to obtain credentials when the remote asks for them.
    ///
    /// Without it, no credentials are sent and no credential helper is run.
    pub fn with_credentials(mut self, authenticate: gix::remote::AuthenticateFn<'static>) -> Self {
        self.authenticate = Some(authenticate);
        self
    }

    /// Adjust the HTTP client before it is built.
    ///
    /// The client starts without a timeout for the whole request, since sending a pack may take
    /// arbitrarily long. `configure` runs after that default is applied, so it can set one.
    pub fn with_http_client(mut self, configure: Box<ConfigureClientFn>) -> Self {
        self.configure_client = Some(configure);
        self
    }

    /// Ask the remote not to send progress messages.
    pub fn quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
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
            authenticate,
            configure_client,
            quiet,
        } = self;
        let (new, remote_ref) = supported_update(&updates)?;
        let repo = remote.repo();

        if repo
            .config_snapshot()
            .string("extensions.compatObjectFormat")
            .is_some()
        {
            return Err(Error::Unsupported(
                "repositories with extensions.compatObjectFormat".into(),
            ));
        }
        if !repo.has_object(new) {
            return Err(Error::LocalObjectMissing(new));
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

        let mut transport = gix::protocol::transport::client::blocking_io::connect::connect(
            url.clone(),
            gix::protocol::transport::client::blocking_io::connect::Options {
                version: Protocol::V1,
                ..Default::default()
            },
        )
        .map_err(Error::boxed(Error::Connect))?;
        configure_transport(repo, &remote, &url, &mut *transport, configure_client)?;

        let mut authenticate = authenticate.unwrap_or_else(|| {
            Box::new(|_action| Ok(None)) as gix::remote::AuthenticateFn<'static>
        });
        let mut handshake_progress = progress.add_child("handshake".into());
        let handshake = gix::protocol::handshake(
            &mut transport,
            Service::ReceivePack,
            &mut authenticate,
            Vec::new(),
            &mut handshake_progress,
        )
        .map_err(Error::boxed(Error::Handshake))?;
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
        let old = match refs
            .iter()
            .find(|r| r.name.as_bstr() == remote_ref.as_bstr())
        {
            Some(r) => r.target,
            None => {
                return Err(Error::Unsupported(
                    "creating a ref that does not exist on the remote".into(),
                ));
            }
        };
        if old == new {
            return Err(Error::Unsupported(
                "updating a remote ref to the value it already has".into(),
            ));
        }

        // The checks and their order follow git's `set_ref_status_for_push()`.
        if remote_ref.as_bstr().starts_with(b"refs/tags/") {
            return Ok(rejected(remote_ref, Rejection::AlreadyExists));
        }
        if !repo.has_object(old) {
            return Ok(rejected(remote_ref, Rejection::FetchFirst));
        }
        let (Some(old_commit), Some(new_commit)) = (
            objects::peel_to_commit(repo, old)?,
            objects::peel_to_commit(repo, new)?,
        ) else {
            return Ok(rejected(remote_ref, Rejection::NeedsForce));
        };
        if !is_ancestor(repo, old_commit, new_commit)? {
            return Ok(rejected(remote_ref, Rejection::NonFastForward));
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
        if quiet && capabilities.contains("quiet") {
            requested.push("quiet".into());
        }
        if capabilities.contains("object-format") {
            requested.push(format!("object-format={}", repo.object_hash()));
        }
        requested.push(format!("agent=gitperoxide/{}", env!("CARGO_PKG_VERSION")));

        let haves: Vec<gix::ObjectId> = refs
            .iter()
            .flat_map(|r| std::iter::once(r.target).chain(r.peeled))
            .chain(advertised_alternates(&advertised))
            .filter(|id| repo.has_object(*id))
            .collect();
        if new_commit != new {
            return Err(Error::Unsupported(
                "pushing an object other than a commit".into(),
            ));
        }

        // As in git, replacements (`refs/replace/`) apply to the fast-forward check above, but
        // objects are selected and packed as they are stored.
        let mut stored = repo.clone();
        stored.objects.ignore_replacements = true;
        let to_send = objects::to_send(&stored, new, &haves, should_interrupt)?;

        if should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }

        let mut command = BString::from(format!("{old} {new} {}", remote_ref.as_bstr()));
        command.push(0);
        command.extend_from_slice(requested.join(" ").as_bytes());

        let mut writer = transport
            .request(WriteMode::Binary, MessageKind::Flush, false)
            .map_err(Error::boxed(Error::Transport))?;
        {
            use std::io::Write;
            writer.write_all(&command).map_err(Error::Io)?;
        }
        writer
            .write_message(MessageKind::Flush)
            .map_err(Error::Io)?;
        let (mut body, mut response) = writer.into_parts();
        pack::write(
            repo,
            to_send,
            ofs_delta,
            &mut body,
            progress,
            should_interrupt,
        )?;
        drop(body);

        let report = report::read(&mut response, side_band, progress)?;
        drop(response);

        if let Err(message) = report.unpack {
            return Err(Error::RemoteUnpack(message));
        }
        let status = match report
            .refs
            .into_iter()
            .find(|(name, _)| name.as_bstr() == remote_ref.as_bstr())
        {
            Some((_, Ok(()))) => Status::Ok,
            Some((_, Err(reason))) => Status::Rejected(Rejection::Remote(reason)),
            None => {
                return Err(Error::Protocol(format!(
                    "the remote reported no status for {}",
                    remote_ref.as_bstr()
                )));
            }
        };
        if status == Status::Ok {
            tracking::update(&remote, remote_ref.as_ref(), new)?;
        }
        Ok(Outcome {
            updates: vec![RefOutcome {
                remote_ref: remote_ref.clone(),
                status,
            }],
        })
    }
}

fn supported_update(updates: &[Update]) -> Result<(gix::ObjectId, &gix::refs::FullName), Error> {
    let update = match updates {
        [update] => update,
        [] => return Err(Error::Unsupported("a push without updates".into())),
        _ => return Err(Error::Unsupported("more than one update in a push".into())),
    };
    let new = update
        .local
        .ok_or_else(|| Error::Unsupported("deleting a remote ref".into()))?;
    match update.expect {
        Expect::FastForward => Ok((new, &update.remote_ref)),
        Expect::Force => Err(Error::Unsupported("forced updates (Expect::Force)".into())),
        Expect::Exactly(_) => Err(Error::Unsupported(
            "conditional updates (Expect::Exactly)".into(),
        )),
        Expect::Absent => Err(Error::Unsupported(
            "creating a ref only if absent (Expect::Absent)".into(),
        )),
    }
}

fn rejected(remote_ref: &gix::refs::FullName, reason: Rejection) -> Outcome {
    Outcome {
        updates: vec![RefOutcome {
            remote_ref: remote_ref.clone(),
            status: Status::Rejected(reason),
        }],
    }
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

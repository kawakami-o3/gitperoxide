use std::fmt;
use std::sync::Arc;

use gix::bstr::BString;

use super::Destination;
use crate::redact;

type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// A push that failed for at least one of its URLs.
///
/// [`Prepare::execute()`](super::Prepare::execute()) describes after which failures the next URL is
/// tried.
///
/// What `Display` and `Debug` show has no user names, passwords and queries of URLs in it.
#[derive(Clone)]
#[non_exhaustive]
pub struct Failure {
    /// The first failure.
    pub error: Arc<Error>,
    /// One entry per URL that was tried, in order. Empty if the push failed before connecting to
    /// any, in which case nothing was sent.
    pub destinations: Vec<Destination>,
    /// The URLs that were not tried, since the push stopped at an earlier one or was interrupted.
    pub not_tried: Vec<BString>,
}

impl Failure {
    pub(super) fn before_connecting(error: Error) -> Failure {
        Failure {
            error: Arc::new(error),
            destinations: Vec::new(),
            not_tried: Vec::new(),
        }
    }
}

impl fmt::Debug for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Failure {
            error,
            destinations,
            not_tried,
        } = self;
        let not_tried: Vec<_> = not_tried
            .iter()
            .map(|url| redact::Url(url.as_ref()))
            .collect();
        f.debug_struct("Failure")
            .field("error", error)
            .field("destinations", destinations)
            .field("not_tried", &not_tried)
            .finish()
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let failed = self.destinations.iter().find(|destination| {
            destination
                .error
                .as_ref()
                .is_some_and(|error| Arc::ptr_eq(error, &self.error))
        });
        match failed {
            Some(destination) => write!(
                f,
                "could not push to {}",
                redact::Url(destination.url.as_ref())
            ),
            None => f.write_str("could not push"),
        }
    }
}

impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

/// Why a push, or the push to one of its URLs, failed.
///
/// A ref the remote refuses is not an error; its [`Status`](super::Status) tells.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The push uses something gitperoxide does not support, or the configuration forbids it. No
    /// update was sent to this URL.
    Unsupported(String),
    /// The name of a remote ref is not below `refs/`. Nothing was sent.
    InvalidRefName(gix::refs::FullName),
    /// An update is malformed, for example its expected value uses another object format than
    /// the repository. Nothing was sent.
    InvalidUpdate(String),
    /// The configuration has no remote with the name given. The name is not repeated here, since it
    /// may be a URL with credentials, passed by mistake.
    RemoteNotFound,
    /// The remote has no URL to push to.
    NoPushUrl,
    /// Connecting to the remote failed.
    Connect(BoxError),
    /// The transport configuration cannot be read or applied.
    Configure(BoxError),
    /// The remote requires credentials and none were accepted: none were configured or returned,
    /// the remote refused them, they would have been sent over plain http or to a host or port
    /// other than the push URL's (after a redirect), or the remote asked for them only after the
    /// initial exchange.
    Authentication(BoxError),
    /// The initial exchange with the remote failed for another reason than authentication, for
    /// example because the server certificate is not trusted or the remote answered 403.
    Handshake(BoxError),
    /// Sending the request failed at the transport level.
    Transport(BoxError),
    /// The local and remote repositories use different object formats.
    ObjectFormatMismatch {
        /// The local object format.
        local: gix::hash::Kind,
        /// The object format the remote advertised.
        remote: gix::hash::Kind,
    },
    /// The remote does not advertise a capability the push requires.
    MissingCapability(&'static str),
    /// The object to push does not exist in the local repository.
    LocalObjectMissing(gix::ObjectId),
    /// Reading the local repository to decide what to send failed.
    Objects(BoxError),
    /// Writing the pack failed.
    Pack(BoxError),
    /// Writing the request or reading the response failed.
    Io(std::io::Error),
    /// The remote's response did not follow the protocol.
    Protocol(String),
    /// The remote could not unpack the pack it received; no ref was updated. The updates have the
    /// status the remote reported for them, usually that it refused them.
    RemoteUnpack(String),
    /// The remote sent an error message instead of a result.
    Remote(String),
    /// The push was interrupted.
    Interrupted,
    /// `push.recurseSubmodules` (or `submodule.recurse`) asks to check that the commits of
    /// submodules that the push refers to are on a remote, and the submodules at these paths, in
    /// the order of their bytes, have commits that no remote-tracking ref of theirs reaches.
    /// Nothing was sent. Push these submodules first.
    UnpushedSubmodules(Vec<BString>),
    /// The check of `push.recurseSubmodules` (or `submodule.recurse`) could not be done, for
    /// something git fails on, such as a submodule path through a symbolic link, or for something
    /// that cannot be read. Nothing was sent.
    SubmoduleCheck(BoxError),
    /// Updating the local remote-tracking ref failed.
    ///
    /// The push itself succeeded, so this is not returned by
    /// [`execute()`](super::Prepare::execute()); it is attached to the ref's
    /// [`RefOutcome`](super::RefOutcome).
    TrackingRef(BoxError),
}

crate::connection::impl_from_connection_error!(Error);

impl Error {
    pub(crate) fn boxed<E>(variant: fn(BoxError) -> Error) -> impl FnOnce(E) -> Error
    where
        E: Into<BoxError>,
    {
        move |err| variant(err.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unsupported(what) => write!(f, "not supported: {what}"),
            Error::InvalidRefName(name) => {
                write!(f, "remote ref name '{}' is not below refs/", name.as_bstr())
            }
            Error::InvalidUpdate(what) => write!(f, "invalid update: {what}"),
            Error::RemoteNotFound => f.write_str("the configuration has no remote with this name"),
            Error::NoPushUrl => f.write_str("the remote has no URL to push to"),
            Error::Connect(_) => f.write_str("could not connect to the remote"),
            Error::Configure(_) => f.write_str("could not configure the transport"),
            Error::Authentication(_) => f.write_str("authentication with the remote failed"),
            Error::Handshake(_) => f.write_str("the initial exchange with the remote failed"),
            Error::Transport(_) => f.write_str("could not send the request"),
            Error::ObjectFormatMismatch { local, remote } => write!(
                f,
                "the local repository uses {local} but the remote uses {remote}"
            ),
            Error::MissingCapability(name) => {
                write!(f, "the remote does not advertise the '{name}' capability")
            }
            Error::LocalObjectMissing(id) => {
                write!(f, "object {id} does not exist in the local repository")
            }
            Error::Objects(_) => f.write_str("could not determine the objects to send"),
            Error::Pack(_) => f.write_str("could not write the pack"),
            Error::Io(_) => f.write_str("I/O error while talking to the remote"),
            Error::Protocol(message) => write!(f, "protocol error: {message}"),
            Error::RemoteUnpack(message) => write!(f, "the remote failed to unpack: {message}"),
            Error::Remote(message) => write!(f, "the remote reported an error: {message}"),
            Error::Interrupted => f.write_str("interrupted"),
            Error::UnpushedSubmodules(paths) => write!(
                f,
                "{} submodule(s) have commits that no remote has",
                paths.len()
            ),
            Error::SubmoduleCheck(_) => f.write_str("could not check the submodules"),
            Error::TrackingRef(_) => f.write_str("could not update the remote-tracking ref"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Connect(err)
            | Error::Configure(err)
            | Error::Authentication(err)
            | Error::Handshake(err)
            | Error::Transport(err)
            | Error::Objects(err)
            | Error::Pack(err)
            | Error::SubmoduleCheck(err)
            | Error::TrackingRef(err) => Some(err.as_ref()),
            Error::Io(err) => Some(err),
            _ => None,
        }
    }
}

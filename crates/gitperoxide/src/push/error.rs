use std::fmt;

type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// A failure that prevents knowing the result of a push.
///
/// A ref the remote refuses is not an error; it is reported in [`super::Outcome`].
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The requested push uses something gitperoxide does not support. No update was sent.
    Unsupported(String),
    /// The name of a remote ref is not below `refs/`. Nothing was sent.
    InvalidRefName(gix::refs::FullName),
    /// An update is malformed, for example its expected value uses another object format than
    /// the repository. Nothing was sent.
    InvalidUpdate(String),
    /// The remote has no URL to push to.
    NoPushUrl,
    /// Connecting to the remote failed.
    Connect(BoxError),
    /// Applying the transport configuration failed.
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
    /// The remote could not unpack the pack it received; no ref was updated.
    RemoteUnpack(String),
    /// The remote sent an error message instead of a result.
    Remote(String),
    /// The push was interrupted before the request was sent.
    Interrupted,
    /// Updating the local remote-tracking ref failed.
    ///
    /// The push itself succeeded, so this is not returned by
    /// [`execute()`](super::Prepare::execute()); it is attached to the ref's
    /// [`RefOutcome`](super::RefOutcome).
    TrackingRef(BoxError),
}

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
            | Error::TrackingRef(err) => Some(err.as_ref()),
            Error::Io(err) => Some(err),
            _ => None,
        }
    }
}

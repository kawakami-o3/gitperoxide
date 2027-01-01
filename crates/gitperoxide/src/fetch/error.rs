//! The error type of fetches.

use std::fmt;

use gix::bstr::BString;

type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Why a fetch, or the update of one ref, failed.
///
/// The messages show neither URLs nor values of settings, which may have credentials in them. Those
/// of the sources, from gix and reqwest, may show URLs, without user names, passwords and queries.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The repository, its configuration or the remote needs something gitperoxide does not
    /// support. Nothing was changed, except that `FETCH_HEAD` may have been emptied.
    Unsupported(String),
    /// The configuration has no remote with this name.
    RemoteNotFound,
    /// The remote has no URL.
    NoUrl,
    /// A refspec given to the fetch is not one that git accepts, or stores refs outside `refs/`.
    /// Nothing was changed.
    InvalidRefspec {
        /// Which of the refspecs, counted from 0. Its text is left out, as it may be a URL with
        /// credentials that was passed by mistake.
        index: usize,
    },
    /// Connecting to the remote failed.
    Connect(BoxError),
    /// The transport could not be configured.
    Configure(BoxError),
    /// The remote asked for credentials, and there were none, or it refused them.
    Authentication(BoxError),
    /// The initial exchange with the remote failed.
    Handshake(BoxError),
    /// The remote uses another object format.
    ObjectFormatMismatch {
        /// The object format of the local repository.
        local: gix::hash::Kind,
        /// The object format of the remote.
        remote: gix::hash::Kind,
    },
    /// Listing the remote's refs or receiving objects failed.
    Transport(BoxError),
    /// The remote sent something that does not follow the protocol.
    Protocol(String),
    /// The refspecs do not fit the remote's refs: a ref that is named does not exist, or two refs
    /// would be stored as the same one. Names with an `@` are left out of the message, as they may
    /// be part of a URL with credentials.
    RefMap(String),
    /// The ref is checked out in a worktree, or used by a rebase or bisection there, so that
    /// changing it would make the worktree and its branch differ.
    CheckedOut(BString),
    /// The remote did not send all objects. If the fetch fails with this, neither refs nor the
    /// boundary of a shallow repository were changed.
    Incomplete,
    /// Writing the received objects failed.
    Pack(BoxError),
    /// Reading objects or refs of the local repository failed.
    Objects(BoxError),
    /// Reading or writing the boundary of a shallow repository (the file `shallow`) failed, such
    /// as because another process has locked it. No refs were changed.
    Shallow(BoxError),
    /// Writing `FETCH_HEAD` failed. No refs were changed.
    FetchHead(std::io::Error),
    /// Writing a ref or its reflog failed.
    Ref(BoxError),
    /// The fetch was interrupted.
    Interrupted,
}

crate::connection::impl_from_connection_error!(Error);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unsupported(what) => write!(f, "not supported: {what}"),
            Error::RemoteNotFound => f.write_str("the configuration has no remote with this name"),
            Error::NoUrl => f.write_str("the remote has no URL to fetch from"),
            Error::InvalidRefspec { index } => {
                write!(f, "the refspec at index {index} cannot be used for a fetch")
            }
            Error::Connect(_) => f.write_str("could not connect to the remote"),
            Error::Configure(_) => f.write_str("could not configure the transport"),
            Error::Authentication(_) => f.write_str("authentication with the remote failed"),
            Error::Handshake(_) => f.write_str("the initial exchange with the remote failed"),
            Error::ObjectFormatMismatch { local, remote } => write!(
                f,
                "the local repository uses {local} but the remote uses {remote}"
            ),
            Error::Transport(_) => f.write_str("could not receive from the remote"),
            Error::Protocol(message) => write!(f, "protocol error: {message}"),
            Error::RefMap(message) => f.write_str(message),
            Error::CheckedOut(name) => write!(f, "'{name}' is checked out in a worktree"),
            Error::Incomplete => f.write_str("the remote did not send all necessary objects"),
            Error::Pack(_) => f.write_str("could not write the received objects"),
            Error::Objects(_) => f.write_str("could not read the local repository"),
            Error::Shallow(_) => {
                f.write_str("could not read or write the boundary of the shallow repository")
            }
            Error::FetchHead(_) => f.write_str("could not write FETCH_HEAD"),
            Error::Ref(_) => f.write_str("could not update the ref"),
            Error::Interrupted => f.write_str("interrupted"),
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
            | Error::Pack(err)
            | Error::Objects(err)
            | Error::Shallow(err)
            | Error::Ref(err) => Some(err.as_ref()),
            Error::FetchHead(err) => Some(err),
            _ => None,
        }
    }
}

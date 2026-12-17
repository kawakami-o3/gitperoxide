//! The error type of clones.

use std::fmt;
use std::path::PathBuf;

use crate::ref_update::BoxError;
use crate::{checkout, fetch};

/// Why a clone failed.
///
/// Unless it is [`Error::Checkout`], nothing that the clone made is left, as far as it could be
/// removed, and the directory was not moved meanwhile. The messages show neither URLs nor values of
/// settings, which may have credentials in them. Those of the sources, from gix and reqwest, may
/// show URLs, without user names, passwords and queries.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The URL, the configuration or the remote needs something gitperoxide does not support.
    Unsupported(String),
    /// The directory to clone into could not be inspected or created, or was moved, removed or
    /// replaced while the clone was going on.
    Destination(std::io::Error),
    /// The directory to clone into exists and is not an empty directory. It was not changed.
    DestinationNotEmpty,
    /// Creating the repository, or writing or reading its configuration, failed.
    Create(BoxError),
    /// Connecting to the remote, or receiving from it, failed. This is never
    /// [`fetch::Error::Unsupported`] or [`fetch::Error::Interrupted`].
    Fetch(fetch::Error),
    /// Writing a ref or its reflog failed, or the remote's `HEAD` leads to no commit.
    Ref(BoxError),
    /// The clone was interrupted.
    Interrupted,
    /// The files could not be checked out. The repository is complete except for them and the
    /// index, and was kept. See the [module documentation](super#if-it-fails) for how to go on.
    #[non_exhaustive]
    Checkout {
        /// The worktree of the repository, as an absolute path.
        directory: PathBuf,
        /// Why it failed.
        source: checkout::Error,
    },
}

impl From<fetch::Error> for Error {
    fn from(err: fetch::Error) -> Self {
        match err {
            fetch::Error::Unsupported(what) => Error::Unsupported(what),
            fetch::Error::Interrupted => Error::Interrupted,
            err => Error::Fetch(err),
        }
    }
}

impl From<crate::connection::Error> for Error {
    fn from(err: crate::connection::Error) -> Self {
        fetch::Error::from(err).into()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unsupported(what) => write!(f, "not supported: {what}"),
            Error::Destination(_) => f.write_str("could not use the directory to clone into"),
            Error::DestinationNotEmpty => {
                f.write_str("the directory to clone into exists and is not an empty directory")
            }
            Error::Create(_) => f.write_str("could not create the repository"),
            Error::Fetch(_) => f.write_str("could not fetch from the remote"),
            Error::Ref(_) => f.write_str("could not write the refs"),
            Error::Interrupted => f.write_str("interrupted"),
            Error::Checkout { .. } => {
                f.write_str("the repository was cloned, but its files could not be checked out")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Destination(err) => Some(err),
            Error::Create(err) | Error::Ref(err) => Some(err.as_ref()),
            Error::Fetch(err) => Some(err),
            Error::Checkout { source, .. } => Some(source),
            Error::Unsupported(_) | Error::DestinationNotEmpty | Error::Interrupted => None,
        }
    }
}

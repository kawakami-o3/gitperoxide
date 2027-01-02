//! A library built on gix (gitoxide) that provides:
//!
//! - [`push`]: a receive-pack client over HTTP(S)
//! - [`fetch`]: fetching from a remote over HTTP(S)
//! - [`clone`]: cloning over HTTP(S), as one operation
//! - [`checkout`]: checkout into an existing worktree (including switch / detach)
//! - [`pull`]: fast-forward-only pull
//! - [`merge`]: merging a commit into the current branch, if it does not conflict
//! - [`reset`]: resetting `HEAD`, the index and the worktree to a commit
//! - [`index`]: updating the index by path or pattern, and writing its tree

#![forbid(unsafe_code)]

/// Use gix through this re-export, so that gix and gitperoxide versions cannot drift apart
/// and leave their types incompatible.
pub use gix;

/// The fork of `reqwest` that gix's HTTP transport uses (gix-reqwest), for configuring the client
/// ([`push::Prepare::with_http_client()`], [`fetch::Prepare::with_http_client()`],
/// [`clone::Prepare::with_http_client()`]) with its types. Those of another `reqwest` do not fit.
///
/// # TLS
///
/// Enable the `rustls` or `native-tls` feature of gitperoxide to push, fetch or clone over https.
/// Alternatively, enable `rustls-no-provider` and install a rustls crypto provider (for example
/// ring's) with `install_default()` before connecting; without an installed provider, building the
/// HTTP client panics, even for `http://` URLs.
///
/// A dependency on `reqwest` with TLS does not enable it here. One on gix-reqwest does, but only
/// where git has no [settings of TLS](push#settings-of-the-http-client), which are refused without
/// one of these features.
///
/// If any crate in the build enables gix-reqwest's `native-tls`, that becomes its default TLS
/// implementation. With such settings, it is the one of gitperoxide's features, and with both,
/// `native-tls`.
pub use reqwest;

pub mod checkout;
pub mod clone;
mod connection;
pub mod fetch;
mod git_config;
mod gitmodules;
mod grafts;
mod head_update;
mod hooks;
mod http_settings;
pub mod index;
mod lookup;
pub mod merge;
pub mod pull;
pub mod push;
mod redact;
mod ref_update;
mod reflog;
mod remote_config;
pub mod reset;
mod shallow;
mod submodule;
mod url_match;
mod worktrees;

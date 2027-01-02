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

/// The `reqwest` that gix's HTTP transport uses, for configuring the client
/// ([`push::Prepare::with_http_client()`], [`fetch::Prepare::with_http_client()`],
/// [`clone::Prepare::with_http_client()`]) with types of the same version.
///
/// # TLS
///
/// Enable the `rustls` or `native-tls` feature of gitperoxide to push, fetch or clone over https.
/// Alternatively, enable `rustls-no-provider` and install a rustls crypto provider (for example
/// ring's) with `install_default()` before connecting; without an installed provider, building the
/// HTTP client panics, even for `http://` URLs.
///
/// Enabling TLS in your own dependency on reqwest instead works only where git has no [settings of
/// TLS](push#settings-of-the-http-client), which are refused without one of these features.
///
/// If any crate in the build enables reqwest's `native-tls`, that becomes reqwest's default TLS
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

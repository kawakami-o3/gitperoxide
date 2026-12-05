//! A library built on gix (gitoxide) that provides:
//!
//! - [`push`]: a receive-pack client over HTTP(S)
//! - [`checkout`]: checkout into an existing worktree (including switch / detach)
//! - [`pull`]: fast-forward-only pull

#![forbid(unsafe_code)]

/// Use gix through this re-export, so that gix and gitperoxide versions cannot drift apart
/// and leave their types incompatible.
pub use gix;

pub mod checkout;
pub mod pull;
pub mod push;

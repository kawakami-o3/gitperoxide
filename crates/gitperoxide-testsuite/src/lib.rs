//! Behaviour test suite, using the git CLI as the reference.
//!
//! Scenarios are written against an implementation-independent [`driver::Driver`]. Push scenarios
//! run against a [`server::Server`] that serves repositories with `git http-backend`; checkout
//! scenarios run in local repositories, built by [`local_changes`] where they have local changes.
//! Fetch scenarios ([`fetch`]) and clone scenarios ([`clone`]) use the same server.
//! Switch scenarios run gitperoxide in a helper process ([`switch`]). The state each driver
//! leaves behind is read back with the git CLI and compared.

pub mod clone;
pub mod driver;
pub mod fetch;
pub mod git;
pub mod local_changes;
pub mod merge;
mod objects;
pub mod proxy;
pub mod pull;
pub mod server;
pub mod snapshot;
pub mod switch;
pub mod tls;

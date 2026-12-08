//! Behaviour test suite, using the git CLI as the reference.
//!
//! Scenarios are written against an implementation-independent [`driver::Driver`]. Push scenarios
//! run against a [`server::Server`] that serves repositories with `git http-backend`; checkout
//! scenarios run in local repositories. The state each driver leaves behind is read back with the
//! git CLI and compared.

pub mod driver;
pub mod git;
pub mod server;
pub mod snapshot;
pub mod tls;

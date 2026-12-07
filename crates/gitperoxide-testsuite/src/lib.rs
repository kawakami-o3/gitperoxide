//! Behaviour test suite, using the git CLI as the reference.
//!
//! Scenarios are written against an implementation-independent [`driver::Driver`] and run against
//! a [`server::Server`] that serves repositories with `git http-backend`. The state each driver
//! leaves behind is read back with the git CLI and compared.

pub mod driver;
pub mod git;
pub mod server;
pub mod tls;

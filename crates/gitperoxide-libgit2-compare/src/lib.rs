//! Records how libgit2's `CheckoutBuilder::safe()` / `force()` differ from git, which
//! gitperoxide's checkout follows.
//!
//! The git CLI is the reference for correctness; this comparison only records differences. The
//! test runs the checkout scenarios with local changes of `gitperoxide-testsuite` with git
//! (`git read-tree -m -u` / `git read-tree --reset -u`) and with git2's `checkout_tree` (which
//! writes the index and leaves `HEAD` alone), and checks that the scenarios where they differ are
//! the ones listed in `DIFFERENCES.md`. libgit2 opens SHA-256 repositories only with an
//! experimental build option, so the comparison uses SHA-1 repositories.
//!
//! The crate is not a default member of the workspace, since it builds libgit2 from source: run
//! it with `cargo test -p gitperoxide-libgit2-compare`.

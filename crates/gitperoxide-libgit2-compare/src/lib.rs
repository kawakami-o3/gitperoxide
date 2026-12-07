//! The place for recording how gitperoxide's checkout differs from libgit2's
//! `CheckoutBuilder::safe()` / `force()`.
//!
//! The git CLI is the reference for correctness; this comparison only records differences. It
//! holds no scenarios while the checkout handles only worktrees without local changes: libgit2's
//! two modes differ when there are local changes or blocked paths, and the comparison comes with
//! the checkout scenarios that have them.

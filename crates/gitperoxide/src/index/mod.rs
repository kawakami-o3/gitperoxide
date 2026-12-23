//! Updating the index path by path, reading it, and writing the tree it describes.
//!
//! ```no_run
//! use gitperoxide::index;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let repo = gix::open(".")?;
//! let interrupt = std::sync::atomic::AtomicBool::new(false);
//! index::update(&repo)
//!     .add("src/main.rs")
//!     .remove("src/old.rs")
//!     .execute(&mut gix::progress::Discard, &interrupt)?;
//! let tree = index::write_tree(&repo, &index::read(&repo)?)?;
//! # Ok(()) }
//! ```
//!
//! [`update()`] does what these git commands do, for any number of paths at once:
//!
//! - [`Prepare::add()`]: `git --literal-pathspecs add -f -- <path>`
//! - [`Prepare::add_entry()`]: `git update-index --add --replace --cacheinfo <mode>,<id>,<path>`
//! - [`Prepare::remove()`]: `git --literal-pathspecs rm --cached -- <path>`
//!
//! The operations are applied in the order of the calls, and the index is written once, after all
//! of them succeeded. After a failure or an interruption it is what it was; blobs that were
//! already written stay in the object database, where nothing refers to them. [`write_tree()`] is
//! `git write-tree`.
//!
//! # Paths
//!
//! Paths are relative to the root of the worktree, with `/` as separator, and name a file or a
//! symbolic link, not a directory or a pattern. As in git, names such as `.git` or `..` are
//! refused, as are those that HFS+ or NTFS treat as `.git`, depending on `core.protectHFS` and
//! `core.protectNTFS`. `index.maxPathLen` is not looked at.
//!
//! With `core.ignoreCase`, a path to add takes the case in which the index has it, or has its
//! directories, as in git. It fails with [`Error::Unsupported`] where the index has several names
//! that differ in case only, or would get a file and a directory whose names do.
//!
//! # Adding files
//!
//! A path to add is what the caller names, so it is added even if it is ignored, and it is an
//! error where git does something else than adding it:
//!
//! - nothing is at the path. Git stages the removal of a tracked path; use [`Prepare::remove()`].
//! - the path is below a symbolic link or in another repository, or is a directory
//! - the entry to replace, or one that has to go since a file cannot be a directory too, is marked
//!   assume-unchanged or skip-worktree, whether the file was changed or not. Git leaves a file
//!   alone that is marked assume-unchanged, without a message, and drops entries that have to go
//!   whatever their marks.
//!
//! The content is converted as git converts it: with the attributes of the worktree's
//! `.gitattributes`, or else the index's, for `text`, `eol`, `crlf`, `ident`, `core.autocrlf` and
//! `core.eol`. With `core.safecrlf=true`, a file whose line endings would not survive is an error;
//! the warning of the default, `core.safecrlf=warn`, is not given.
//!
//! A file to which a filter driver applies fails with [`Error::Unsupported`] unless
//! [`Prepare::run_filters()`] allows to run it. What that means is described in
//! [`checkout`](crate::checkout#filter-drivers); here, the `clean` command or process is run.
//!
//! Off Unix, symbolic links and files that the index has as executable are not supported, except
//! where `core.symlinks` and `core.fileMode` are false.
//!
//! # Removing entries
//!
//! The worktree is left alone. Content that is in the index only, neither in `HEAD` nor in the
//! worktree, is not dropped unless [`Prepare::discard_staged()`] is set, as `git rm --cached`
//! needs `-f` for it. This also protects entries marked assume-unchanged, which git does not
//! check, and submodules, whose repository is not looked at: with a non-empty directory, they
//! have to be the same as in `HEAD`.
//!
//! # The index file
//!
//! The index is written in version 2 or 3 without extensions, which git and gix accept. The
//! extensions are caches, except for the one with which `git checkout -m` brings back resolved
//! conflicts.
//!
//! The modification time of the index file is the time at which it was locked. Git and gix compare
//! a file whose modification time is not before that of the index by content, so a change made
//! while the index was updated is found. gix keeps an index it has read
//! ([`gix::Repository::index()`]) until the file has a newer time, which on a filesystem with
//! coarse timestamps, or after a previous index from the future, may not be the case: use
//! [`read()`] to read what was written.
//!
//! # What is not supported
//!
//! The following fail with [`Error::Unsupported`]:
//!
//! - what a [checkout](crate::checkout#what-is-not-supported) refuses about the configuration and
//!   the attribute files, such as `working-tree-encoding`, `$GIT_DIR/info/attributes`,
//!   `core.sharedRepository`, and `core.sparseCheckout`. Attribute files are only looked at where
//!   they apply to a file that is converted.
//! - a sparse index
//! - a `post-index-change` hook, unless [`Prepare::skip_hooks()`] is set
//! - with `core.symlinks=false`, a file that stands for a symbolic link and that attributes would
//!   convert

mod entries;
mod error;
mod names;
mod update;
mod write_tree;

use std::sync::atomic::AtomicBool;

use gix::bstr::BString;
use gix::objs::tree::EntryKind;

pub use crate::checkout::{FilterError, PathError};
pub use error::Error;

/// Prepare an update of the index of `repo`. Nothing happens until [`Prepare::execute()`].
pub fn update(repo: &gix::Repository) -> Prepare<'_> {
    Prepare {
        repo,
        operations: Vec::new(),
        run_filters: false,
        skip_hooks: false,
        discard_staged: false,
    }
}

/// Read the index of `repo` from disk, whatever index `repo` has read before. Without an index
/// file, it is empty.
pub fn read(repo: &gix::Repository) -> Result<gix::index::State, Error> {
    Ok(crate::checkout::read_index(repo)?)
}

/// Write the tree that `index` describes, with the trees below it, and return its id.
///
/// `index` may be the one of the repository ([`read()`]) or one made in memory. It is not
/// changed, and neither is the index file: git also stores the ids of the trees there, to be
/// faster the next time.
///
/// Intent-to-add entries are left out, as in git, and so are entries flagged as removed
/// (`gix::index::entry::Flags::REMOVE`).
///
/// Everything is checked before the first tree is written. This fails if there are unmerged
/// entries, if the entries cannot make a tree, or if one of their objects is not in the
/// repository, except for the commits of submodules, and in a partial clone, for entries marked
/// skip-worktree.
pub fn write_tree(
    repo: &gix::Repository,
    index: &gix::index::State,
) -> Result<gix::ObjectId, Error> {
    write_tree::run(repo, index)
}

/// An update of the index, to be run with [`Prepare::execute()`].
pub struct Prepare<'repo> {
    repo: &'repo gix::Repository,
    operations: Vec<Operation>,
    run_filters: bool,
    skip_hooks: bool,
    discard_staged: bool,
}

enum Operation {
    Add(BString),
    AddEntry {
        path: BString,
        mode: EntryKind,
        id: gix::ObjectId,
    },
    Remove(BString),
}

/// What an update did.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct Outcome {
    /// Whether the index was written. It is not if it already had everything.
    pub changed: bool,
    /// Files for which a filter driver that is not required failed. They were added without it,
    /// as in git.
    pub unfiltered: Vec<PathError>,
}

impl Prepare<'_> {
    /// Add the file or symbolic link at `path` with its content, or update its entry. An unmerged
    /// path is resolved.
    // The name is that of `git add`; nothing here is a sum.
    #[allow(clippy::should_implement_trait)]
    pub fn add(mut self, path: impl Into<BString>) -> Self {
        self.operations.push(Operation::Add(path.into()));
        self
    }

    /// Add an entry for `path` with an object of the repository, whatever is in the worktree, or
    /// replace the entry. An unmerged path is resolved.
    ///
    /// The object must be a blob, or for a submodule ([`EntryKind::Commit`]), the id of a commit,
    /// which does not have to be in the repository. The path is taken as it is, also with
    /// `core.ignoreCase`.
    pub fn add_entry(
        mut self,
        path: impl Into<BString>,
        mode: EntryKind,
        id: impl Into<gix::ObjectId>,
    ) -> Self {
        self.operations.push(Operation::AddEntry {
            path: path.into(),
            mode,
            id: id.into(),
        });
        self
    }

    /// Remove the entry of `path`, or all its entries if it is unmerged. The path has to be
    /// written as the index has it, also with `core.ignoreCase`.
    pub fn remove(mut self, path: impl Into<BString>) -> Self {
        self.operations.push(Operation::Remove(path.into()));
        self
    }

    /// Run the filter drivers that the configuration defines (`filter.<driver>.*`) for the files
    /// they apply to, as git runs them, instead of failing with [`Error::Unsupported`].
    pub fn run_filters(mut self, run: bool) -> Self {
        self.run_filters = run;
        self
    }

    /// Go on without running the `post-index-change` hook, instead of failing with
    /// [`Error::Unsupported`] if there is one.
    pub fn skip_hooks(mut self, skip: bool) -> Self {
        self.skip_hooks = skip;
        self
    }

    /// Let [`Prepare::remove()`] drop entries whose content is neither in `HEAD` nor in the
    /// worktree, instead of failing with [`Error::StagedChanges`].
    pub fn discard_staged(mut self, discard: bool) -> Self {
        self.discard_staged = discard;
        self
    }

    /// Apply the operations and write the index.
    ///
    /// The index is locked meanwhile. `should_interrupt` is checked until the index is written.
    pub fn execute(
        self,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Error> {
        update::run(self, progress, should_interrupt)
    }
}

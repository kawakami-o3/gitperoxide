//! Updating the index by path or pattern, reading it, and writing the tree it describes.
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
//! - [`Prepare::remove_file()`]: `git --literal-pathspecs rm -- <path>`
//! - [`Prepare::add_all()`]: `git add --all -- <patterns>`
//! - [`Prepare::update_tracked()`]: `git add --update -- <patterns>`
//! - [`Prepare::unstage()`]: `git reset -- <patterns>`
//! - [`Prepare::reset_to()`]: `git reset <tree-ish> -- <patterns>`
//!
//! The operations are applied in the order of the calls, and the index is written once, after all
//! of them succeeded. Only then are files deleted. After a failure or an interruption, the index
//! and the files are what they were; blobs that were already written stay in the object database,
//! where nothing refers to them. [`write_tree()`] is `git write-tree`.
//!
//! # Paths
//!
//! Paths are relative to the root of the worktree, with `/` as separator, and name a file, a
//! symbolic link or a submodule, not another directory or a pattern. As in git, names such as
//! `.git` or `..` are refused, as are those that HFS+ or NTFS treat as `.git`, depending on
//! `core.protectHFS` and `core.protectNTFS`. `index.maxPathLen` is not looked at.
//!
//! With `core.ignoreCase`, a path to add takes the case in which the index has it, or has its
//! directories, as in git. On macOS with `core.precomposeUnicode`, names are composed, but where
//! the index has one that is not, it is kept, whereas git adds a second entry for the same file. It
//! fails with [`Error::Unsupported`] where the index has several names that differ in this way
//! only, or would get a file and a directory whose names do.
//!
//! # Adding files
//!
//! A path to add is what the caller names, so it is added even if it is ignored, and it is an
//! error where git does something else than adding it:
//!
//! - nothing is at the path. Git stages the removal of a tracked path; use [`Prepare::remove()`].
//! - the path is below a symbolic link or in another repository, or is a directory that is not a
//!   repository
//! - the entry to replace, or one that has to go since a file cannot be a directory too, is marked
//!   assume-unchanged or skip-worktree, whether the file was changed or not. Git leaves a file
//!   alone that is marked assume-unchanged, without a message, and drops entries that have to go
//!   whatever their marks.
//!
//! A submodule gets the commit of its `HEAD`. A repository that the index does not have as a
//! submodule is refused unless [`Prepare::add_repositories()`] is set.
//!
//! The content is converted as git converts it: with the attributes of the worktree's
//! `.gitattributes`, or else the index's at that point of the update, for `text`, `eol`, `crlf`,
//! `ident`, `core.autocrlf` and `core.eol`. The system and global attribute files apply as in
//! [`checkout`](crate::checkout#conversions). With `core.safecrlf=true`, a file whose line endings
//! would not survive is an error; the warning of the default, `core.safecrlf=warn`, is not given.
//!
//! A file to which a filter driver applies fails with [`Error::Unsupported`] unless
//! [`Prepare::run_filters()`] allows to run it. What that means is described in
//! [`checkout`](crate::checkout#filter-drivers); here, the `clean` command or process is run.
//!
//! Off Unix, symbolic links and files that the index has as executable are not supported, except
//! where they were not changed, or `core.symlinks` and `core.fileMode` are false.
//!
//! # Patterns
//!
//! All operations that take patterns, and [`checkout::restore()`](crate::checkout::restore()), read
//! them in the same way: these are the patterns of git (`gitglossary(7)`, "pathspec"), relative to
//! the root of the worktree: a file, a directory with all that is in it, or a name with wildcards,
//! where `*` matches `/` too. The magic `top`, `literal`, `glob`, `icase` and `exclude` is
//! supported, `attr` is not. A pattern that excludes, such as `:!target`, applies to what the other
//! patterns of the same call select. Only patterns that exclude, or here, no pattern at all, select
//! everything. With `core.ignoreCase`, patterns that exclude ignore case, which git does not do.
//! For a path that is not meant as a pattern, use [`Prepare::add()`] or `:(literal)`. The
//! environment variables with which git reads patterns in another way (`GIT_LITERAL_PATHSPECS` and
//! others) are not looked at.
//!
//! The rest of this section is about [`Prepare::add_all()`] and [`Prepare::update_tracked()`]. An
//! entry is removed only if looking for its file shows that it is not there. What cannot be read
//! is an error: a file, a directory, or a file with rules for ignored files. Git goes on with a
//! warning, except for the content of a file. On Windows, an entry with a name that Windows does
//! not allow is such an error too. An entry that is not in the worktree is removed, also one that
//! [`Prepare::add_entry()`] added before in the same update. Entries marked assume-unchanged or
//! skip-worktree are left alone. For files whose metadata does not show that they are unchanged,
//! such as after a clone, a filter driver that applies has to run.
//!
//! Ignored files are left alone. Naming one is an error ([`Error::Ignored`]), where git adds the
//! other files and then fails. Excluding one is not naming it, and tracked files are not ignored.
//! See [`Prepare::add_ignored()`].
//!
//! These also differ from git:
//!
//! - A pattern has to match a file to add or an entry, and one that names a directory, something
//!   that was looked at ([`Error::Unmatched`]). Git accepts whatever exists, such as a file in a
//!   nested repository, without adding it.
//! - With `core.ignoreCase`, patterns that exclude ignore case, and other patterns fail if the
//!   index has their name in another case only. Git takes new files for them and leaves out
//!   changes. Files that the filesystem does not take for the same are refused.
//! - A pattern that excludes may lead through a symbolic link or into a submodule. Others fail with
//!   [`Error::Beyond`].
//! - Entries of `.gitattributes` files that are gone are removed first, so all files are converted
//!   with the attributes that remain.
//! - A submodule is refused if its repository cannot be read. A file that became a repository
//!   without commits is refused.
//! - On Windows, tracked files below a directory that became a symbolic link or a junction are
//!   refused, and so are links to directories that patterns select.
//!
//! # Removing entries
//!
//! The worktree is left alone. Content that is in the index only, neither in `HEAD` nor in the
//! worktree, is not dropped unless [`Prepare::discard_staged()`] is set, as `git rm --cached`
//! needs `-f` for it. This also protects entries marked assume-unchanged, which git does not
//! check, and submodules: with a non-empty directory, the commit has to be the one in `HEAD`, or
//! the one that is checked out in the submodule.
//!
//! # Resetting entries
//!
//! [`Prepare::unstage()`] and [`Prepare::reset_to()`] make the index have what a tree has at the
//! selected paths, whatever is staged there. The patterns are [those above](#patterns), and select
//! among the paths of the index and of the tree, so that an entry that was removed comes back.
//! `HEAD`, the worktree and an operation in progress are left alone, and no file is read, except for
//! those whose entries stay and may hide a change.
//!
//! An entry that has the blob and the mode of the tree stays as it is. Another one is replaced and
//! keeps its skip-worktree mark, and an unmerged path is resolved. Entries marked assume-unchanged
//! or skip-worktree are selected like others.
//!
//! These differ from git:
//!
//! - A pattern has to match a path of the index or the tree ([`Error::Unmatched`]), unless it names
//!   the root. Git ignores one that does not.
//! - Where the tree has a file and the index a directory, or the other way round, an entry may have
//!   to go that no pattern selects, such as `d` for `d/x`. Git drops it. Here, one with content
//!   that is not in `HEAD` is an error ([`Error::StagedChanges`]) unless
//!   [`Prepare::discard_staged()`] is set, and one that is marked assume-unchanged or skip-worktree
//!   is refused.
//! - An intent-to-add entry is replaced if the tree has an empty file at its path. Git leaves it.
//! - The metadata of the entries is not refreshed, as with `git reset --no-refresh`.
//!
//! # Deleting files
//!
//! [`Prepare::remove_file()`] deletes a file too, and the directories that become empty. What
//! would be lost is an error unless [`Prepare::discard_changes()`] is set:
//!
//! - [`Error::StagedChanges`]: the entry is not the same as in `HEAD`
//! - [`Error::LocalChanges`]: the file is not the same as its entry. Unlike git, this also protects
//!   files marked assume-unchanged, and conflicts that are being resolved: the file of an unmerged
//!   path has to be one of its versions.
//!
//! A file that is gone already is fine, whatever is staged. Files are compared by content unless
//! the index has their exact metadata, which off Unix proves too little. Comparing a file to which
//! a filter driver applies, such as one of Git LFS right after a clone, fails with
//! [`Error::Unsupported`] unless [`Prepare::run_filters()`] is set.
//!
//! The files are deleted after the index was written, when it is no longer locked. One that cannot
//! be deleted, or that was changed in the meantime, is an untracked file then, and is reported in
//! [`Outcome::not_removed`]. Git deletes first, and keeps all entries if the first file cannot be
//! deleted. On Windows, a symbolic link to a directory is not deleted.
//!
//! Whether a file was changed in the meantime is told by its metadata. On a filesystem that keeps
//! whole seconds only, a change within the second that leaves the size as it is goes unnoticed, and
//! off Unix, so does one after which the modification time was set back.
//!
//! These are refused, with [`Prepare::discard_changes()`] too:
//!
//! - a path below a symbolic link ([`Error::Beyond`]). Git deletes the file that the link leads
//!   to.
//! - a path that has become a directory. Use [`Prepare::remove()`] for the entry alone.
//! - a submodule. Git moves its repository away, deletes its worktree, and changes `.gitmodules`.
//! - a path for whose file the index has another name too, with `core.ignoreCase` or on macOS
//! - an entry marked skip-worktree
//! - an entry with a name that must not be in an index ([`Error::InvalidPath`]). Use
//!   [`Prepare::remove()`], with [`Prepare::discard_staged()`] if `HEAD` does not have it.
//! - adding files from the worktree later in the same update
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
//!   the attribute files, such as `working-tree-encoding`, `core.sharedRepository`, and
//!   `core.sparseCheckout`. The content of a `.gitattributes` only matters where it applies to a
//!   file that is converted, that of `info/attributes` and the global attribute file always.
//! - a sparse index
//! - a `post-index-change` hook, unless [`Prepare::skip_hooks()`] is set
//! - patterns that go by attributes (`:(attr:...)`)
//! - a `core.excludesFile` without a value or that cannot be expanded, on which git fails, or that
//!   starts with `%(prefix)/`, for [`Prepare::add_all()`]
//! - with `core.symlinks=false`, a file that stands for a symbolic link and that attributes would
//!   convert

mod entries;
mod error;
pub(crate) mod names;
pub(crate) mod pattern;
mod update;
mod walk;
mod worktree;
mod write_tree;

use std::sync::atomic::AtomicBool;

use gix::bstr::BString;
use gix::objs::tree::EntryKind;

pub use crate::checkout::{FilterError, PathError};
pub use error::Error;
pub(crate) use update::Lock;

/// Prepare an update of the index of `repo`. Nothing happens until [`Prepare::execute()`].
pub fn update(repo: &gix::Repository) -> Prepare<'_> {
    Prepare {
        repo,
        operations: Vec::new(),
        run_filters: false,
        skip_hooks: false,
        discard_staged: false,
        discard_changes: false,
        add_ignored: false,
        add_repositories: false,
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
    discard_changes: bool,
    add_ignored: bool,
    add_repositories: bool,
}

enum Operation {
    Add(BString),
    AddEntry {
        path: BString,
        mode: EntryKind,
        id: gix::ObjectId,
    },
    Remove(BString),
    RemoveFile(BString),
    AddAll(Vec<BString>),
    UpdateTracked(Vec<BString>),
    /// Make the index have what this index of a tree has.
    Reset(Box<gix::index::State>),
    /// Do so for the paths that the patterns select, with a tree, or that of `HEAD`.
    ResetPaths(Option<gix::ObjectId>, Vec<BString>),
}

/// Make the index of `repo` have what `target` has, the index of a tree, as
/// `git reset --mixed --no-refresh` does. Hooks are not looked for.
pub(crate) fn reset(
    repo: &gix::Repository,
    target: gix::index::State,
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<(), Error> {
    let mut prepare = update(repo).skip_hooks(true);
    prepare.operations.push(Operation::Reset(Box::new(target)));
    prepare.execute(progress, should_interrupt)?;
    Ok(())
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
    /// Files that [`Prepare::remove_file()`] could not delete, or that were changed in the
    /// meantime. They remain in the worktree, and the index no longer has them.
    pub not_removed: Vec<PathError>,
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

    /// Like [`Prepare::remove()`], and delete the file or symbolic link from the worktree, with
    /// the directories that become empty. See [what is refused](self#deleting-files).
    ///
    /// A file that could not be deleted does not fail the update: look at
    /// [`Outcome::not_removed`].
    pub fn remove_file(mut self, path: impl Into<BString>) -> Self {
        self.operations.push(Operation::RemoveFile(path.into()));
        self
    }

    /// Make the index have what the worktree has at the paths that `patterns` select: files that
    /// were changed or are new, and entries whose files are gone (`git add --all`). Without
    /// patterns, this is all of the worktree. See [the patterns](self#patterns).
    pub fn add_all<P: Into<BString>>(mut self, patterns: impl IntoIterator<Item = P>) -> Self {
        let patterns = patterns.into_iter().map(Into::into).collect();
        self.operations.push(Operation::AddAll(patterns));
        self
    }

    /// Like [`Prepare::add_all()`], but only for paths that the index has (`git add --update`).
    pub fn update_tracked<P: Into<BString>>(
        mut self,
        patterns: impl IntoIterator<Item = P>,
    ) -> Self {
        let patterns = patterns.into_iter().map(Into::into).collect();
        self.operations.push(Operation::UpdateTracked(patterns));
        self
    }

    /// Take back what is staged at the paths that `patterns` select: give the index the entries that
    /// the tree of `HEAD` has there, and remove those that it does not have
    /// (`git reset -- <patterns>`). Without patterns, this is all of the index (`git reset -- .`).
    /// Before the first commit, the entries are removed. See [resetting entries](self#resetting-entries).
    pub fn unstage<P: Into<BString>>(mut self, patterns: impl IntoIterator<Item = P>) -> Self {
        let patterns = patterns.into_iter().map(Into::into).collect();
        self.operations.push(Operation::ResetPaths(None, patterns));
        self
    }

    /// Like [`Prepare::unstage()`], with the entries of `tree_ish`: a tree, or a commit or tag that
    /// leads to one (`git reset <tree-ish> -- <patterns>`).
    pub fn reset_to<P: Into<BString>>(
        mut self,
        tree_ish: impl Into<gix::ObjectId>,
        patterns: impl IntoIterator<Item = P>,
    ) -> Self {
        let patterns = patterns.into_iter().map(Into::into).collect();
        self.operations
            .push(Operation::ResetPaths(Some(tree_ish.into()), patterns));
        self
    }

    /// Let [`Prepare::add_all()`] add ignored files too (`git add --force`), instead of leaving
    /// them alone or, if a pattern names them, failing with [`Error::Ignored`]. The same goes for
    /// submodules whose `submodule.<name>.ignore` is `all`, which are left alone unless a pattern
    /// names them.
    pub fn add_ignored(mut self, add: bool) -> Self {
        self.add_ignored = add;
        self
    }

    /// Let repositories in the worktree that the index does not have as submodules be added as
    /// such, with the commit of their `HEAD`, instead of failing with [`Error::Unsupported`].
    ///
    /// Git adds them with a warning, since whoever clones the repository does not learn where
    /// their commits are to be found.
    pub fn add_repositories(mut self, add: bool) -> Self {
        self.add_repositories = add;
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
    /// worktree, instead of failing with [`Error::StagedChanges`]. [`Prepare::unstage()`] and
    /// [`Prepare::reset_to()`] may then drop entries that their patterns do not select, too.
    pub fn discard_staged(mut self, discard: bool) -> Self {
        self.discard_staged = discard;
        self
    }

    /// Let [`Prepare::remove_file()`] delete files whatever they contain and whatever is staged,
    /// as `git rm -f` does, instead of failing with [`Error::LocalChanges`] or
    /// [`Error::StagedChanges`]. What is lost cannot be brought back.
    pub fn discard_changes(mut self, discard: bool) -> Self {
        self.discard_changes = discard;
        self
    }

    /// Apply the operations, write the index, and then delete the files of
    /// [`Prepare::remove_file()`].
    ///
    /// The index is locked until it is written, and `should_interrupt` is checked until then.
    pub fn execute(
        self,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Error> {
        update::run(self, progress, should_interrupt)
    }
}

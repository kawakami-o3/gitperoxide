//! `git restore`: what to restore from, and the hooks and filters of it.

use std::sync::atomic::AtomicBool;

use gix::bstr::BString;

use super::{Error, Outcome, engine, filter};
use crate::index::pattern::Selection;
use crate::lookup;

/// Prepare restoring the files that `patterns` select in the worktree of `repo` from the index,
/// like `git restore -- <patterns>`. Local changes to them are lost.
///
/// The patterns are [those of the `index` module](mod@crate::index#patterns), relative to the root
/// of the worktree, such as `"."` for everything. Without any, the restore fails with
/// [`Error::Unsupported`]. See [Restoring files](mod@crate::checkout#restoring-files).
///
/// ```no_run
/// # use std::sync::atomic::AtomicBool;
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use gitperoxide::{checkout, gix};
///
/// let repo = gix::open("path/to/repository")?;
/// checkout::restore(&repo, ["src/main.rs"])
///     .execute(&mut gix::progress::Discard, &AtomicBool::new(false))?;
/// # Ok(())
/// # }
/// ```
pub fn restore<P: Into<BString>>(
    repo: &gix::Repository,
    patterns: impl IntoIterator<Item = P>,
) -> Restore<'_> {
    Restore {
        repo,
        patterns: patterns.into_iter().map(Into::into).collect(),
        source: None,
        staged: false,
        run_filters: false,
        skip_hooks: false,
    }
}

/// A restore that is ready to run with [`Restore::execute()`].
pub struct Restore<'repo> {
    repo: &'repo gix::Repository,
    patterns: Vec<BString>,
    source: Option<gix::ObjectId>,
    staged: bool,
    run_filters: bool,
    skip_hooks: bool,
}

impl Restore<'_> {
    /// Restore from `tree_ish`, a tree, or a commit or tag that leads to one, instead of the index
    /// (`git restore --source=<tree-ish>`). Files that it does not have are removed. The index
    /// stays as it is, unless [`Restore::staged()`] is set.
    pub fn source(mut self, tree_ish: impl Into<gix::ObjectId>) -> Self {
        self.source = Some(tree_ish.into());
        self
    }

    /// Restore the index, too (`git restore --staged --worktree`). Without a
    /// [`source`](Restore::source()), this restores from `HEAD`, and fails with [`Error::Head`] if
    /// it has no commit.
    ///
    /// To restore only the index, use
    /// [`index::Prepare::unstage()`](crate::index::Prepare::unstage).
    pub fn staged(mut self, staged: bool) -> Self {
        self.staged = staged;
        self
    }

    /// Run the filter drivers that the configuration defines (`filter.<driver>.*`) for the files
    /// they apply to, as git runs them, instead of failing with [`Error::Unsupported`]. See the
    /// [module documentation](mod@crate::checkout#filter-drivers) for what this allows and what it
    /// does not.
    pub fn run_filters(mut self, run: bool) -> Self {
        self.run_filters = run;
        self
    }

    /// Go on without running the hooks git would run, instead of failing with
    /// [`Error::Unsupported`] if there are any. See the [module
    /// documentation](mod@crate::checkout#hooks).
    pub fn skip_hooks(mut self, skip: bool) -> Self {
        self.skip_hooks = skip;
        self
    }

    /// Restore the files, which loses local changes to them.
    ///
    /// `should_interrupt` is checked until the first file is changed; once that happened, the
    /// restore runs to the end. If a file cannot be written ([`Error::Write`]), the others are
    /// restored all the same, unless it is because a directory in the way could not be emptied, and
    /// the index stays as it was. With [`Error::Index`], files may have been restored, too. The
    /// same restore can be run again.
    pub fn execute(
        self,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Error> {
        let Restore {
            repo,
            patterns,
            source,
            staged,
            run_filters,
            skip_hooks,
        } = self;
        let repo = &lookup::current(repo);
        crate::git_config::check_storage(repo.config_snapshot().plumbing())
            .map_err(Error::Unsupported)?;
        let workdir = repo.workdir().ok_or(Error::NoWorktree)?.to_owned();
        if patterns.is_empty() {
            return Err(Error::Unsupported(
                "restoring without a pattern; use '.' for everything".into(),
            ));
        }
        let fs = repo
            .filesystem_options()
            .map_err(Error::boxed(Error::Status))?;
        let selection = Selection::new(&patterns, fs.ignore_case, fs.precompose_unicode)
            .map_err(Error::Pattern)?;
        if !skip_hooks {
            // git runs `post-checkout` for a restore, too.
            let hooks: &[&str] = if staged || source.is_none() {
                &["post-index-change", "post-checkout"]
            } else {
                &["post-checkout"]
            };
            super::check_hooks(repo, hooks)?;
        }

        let lock = super::lock_index(repo)?;
        let index = super::read_index(repo)?;
        let mut metadata = filter::Metadata::default();
        let tree = match source {
            Some(id) => {
                let tree = super::peel_to_tree(repo, id)?;
                metadata.treeish = Some(match super::commit_and_tree(repo, id) {
                    Ok((commit, _)) => commit,
                    Err(Error::NotACommit(_)) => tree,
                    Err(err) => return Err(err),
                });
                Some(tree)
            }
            None if staged => {
                let head = super::read_head(repo)?;
                let Some(value) = head.value else {
                    return Err(Error::Head("HEAD has no commit to restore from".into()));
                };
                let (commit, tree) = super::commit_and_tree(repo, value)?;
                metadata.treeish = Some(commit);
                metadata.ref_name = Some(match head.end {
                    Some(name) => name.as_bstr().to_owned(),
                    None => "HEAD".into(),
                });
                Some(tree)
            }
            None => None,
        };
        let source = tree
            .map(|tree| super::entries_of_tree(repo, tree))
            .transpose()?;
        engine::restore::restore(
            engine::restore::Restore {
                repo,
                workdir: &workdir,
                lock,
                index,
                source,
                staged,
                selection,
                filters: engine::Filters {
                    run: run_filters,
                    metadata,
                },
            },
            progress,
            should_interrupt,
        )
    }
}

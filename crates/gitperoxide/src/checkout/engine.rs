//! The worktree update engine: moves the index and the worktree to a target index after checking
//! that nothing would be lost, and that the change is one gitperoxide supports.
//!
//! All checks run before the first change. The order of the changes follows git: files are
//! removed first, then directories that became empty, then files are written, and the index last.

pub(crate) mod restore;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use gix::Progress;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::index::entry::{Flags, Mode as EntryMode, Stat};

use super::convert::{self, Converter};
use super::decision::{self, Current, Decision, Tree, Worktree};
use super::filter::{self, Driver};
use super::global_attributes;
use super::{Error, LocalChange, LocalChangeKind, Mode, Outcome, PathError};

/// How local changes are treated.
pub(crate) enum Rule {
    /// A two-way merge from `head` (the tree `HEAD` points to, as an index), like
    /// `git read-tree -m -u`: local changes are kept, or the update is refused if it would lose
    /// them.
    TwoWayMerge { head: gix::index::State },
    /// A reset, like `git read-tree --reset -u`: local changes are discarded. `head` is the tree
    /// `HEAD` points to; its paths are checked for blocked parents and changes between files and
    /// directories, as with a two-way merge.
    Reset { head: gix::index::State },
}

impl Rule {
    fn parts(&self) -> (Mode, &gix::index::State) {
        match self {
            Rule::TwoWayMerge { head } => (Mode::Safe, head),
            Rule::Reset { head } => (Mode::Force, head),
        }
    }
}

/// An update of the index and the worktree to `target`.
pub(crate) struct Update<'a> {
    pub repo: &'a gix::Repository,
    pub workdir: &'a Path,
    /// The lock of the index, held until the new index is written to it.
    pub lock: gix::lock::File,
    /// The current index, read after `lock` was acquired.
    pub index: gix::index::State,
    pub rule: Rule,
    /// The index to move to, with stage 0 entries only.
    pub target: gix::index::State,
    /// This is the checkout of a clone. Nothing is in the way of the files in its new worktree, so
    /// what another program puts there meanwhile is not replaced. `submodule.recurse` is not read,
    /// as `git clone` does not.
    pub is_clone: bool,
    pub filters: Filters,
}

/// Whether and how filter drivers run.
#[derive(Debug, Default)]
pub(crate) struct Filters {
    /// Run the drivers that apply, instead of refusing the checkout.
    pub run: bool,
    /// What a filter process gets as `ref` and `treeish`.
    pub metadata: filter::Metadata,
}

/// Run `update`, checking `should_interrupt` until the first change.
pub(crate) fn update(
    update: Update<'_>,
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<Outcome, Error> {
    let Update {
        repo,
        workdir,
        lock,
        index,
        rule,
        target,
        is_clone,
        filters,
    } = update;
    let (mode, head) = rule.parts();

    check_repository(repo)?;
    for (state, what) in [
        (&index, "index"),
        (head, "tree of HEAD"),
        (&target, "target tree"),
    ] {
        if state.is_sparse() {
            return Err(Error::Unsupported(format!("a sparse {what}")));
        }
    }
    // Like git, refuse an unmerged index before looking at any path.
    if mode == Mode::Safe && index.entries().iter().any(|entry| entry.stage_raw() != 0) {
        return Err(Error::Unmerged);
    }
    // The same settings decide how gix-status looks at the worktree.
    let fs = repo
        .filesystem_options()
        .map_err(Error::boxed(Error::Status))?;
    // Unlike `fs`, which falls back to a default, whether `core.symlinks` is set at all.
    let symlinks_setting = repo.config_snapshot().boolean("core.symlinks");
    for (state, what) in [
        (&index, "index"),
        (head, "tree of HEAD"),
        (&target, "target tree"),
    ] {
        check_entries(state, what, fs.executable_bit, symlinks_setting)?;
    }
    let states = [&target, &index, head];
    if !is_clone {
        check_recurse(repo, states)?;
    }
    check_gitlinks(states)?;
    let key = |path: &BStr| fs_key(path, fs.ignore_case, fs.precompose_unicode);
    check_same_names(entry_paths(&target), "the target tree", key, |_| true)?;
    check_file_directory_changes([&target, &index, head])?;
    check_attribute_files(repo, workdir, &[&target, &index])?;
    check_attribute_links(workdir, &[&target, &index, head])?;

    // gix-status never runs filter drivers; they run only to write files, where allowed.
    let drivers = convert::defined_drivers(&repo.config_snapshot());
    let run_drivers = filters.run && !drivers.is_empty();
    // Before anything is compared, so that a change made after it is found again once the
    // drivers ran.
    let recorded = if run_drivers {
        Some(Recorded::take(workdir, [&index, head, &target])?)
    } else {
        None
    };
    // The copy reads the attribute files that git reads; `repo` is left as the caller opened it.
    let quiet = convert::without_drivers(&global_attributes::apply(repo)?)?;
    let mut status = worktree_status(&quiet, &index, fs.symlink, &drivers, should_interrupt)?;
    let recorded = match recorded {
        Some(mut recorded) => {
            recorded.add(workdir, status.keys().map(|path| path.as_bstr()))?;
            Some(recorded)
        }
        None => None,
    };
    // Created once the first driver runs, and shared by `clean` and `smudge`, so that a
    // `process` starts once, as with git.
    let mut runner: Option<filter::Runner<'_>> = None;
    let mut read_drivers: HashMap<BString, Driver> = HashMap::new();
    let compared = Compared {
        repo,
        quiet: &quiet,
        workdir,
        index: &index,
        head,
        target: &target,
        mode,
        drivers: &drivers,
        run_drivers,
    };
    let launch = Launcher {
        metadata: &filters.metadata,
        should_interrupt,
    };
    compare_converted(
        compared,
        &mut status,
        (&mut runner, launch),
        &mut read_drivers,
    )?;
    let mut plan = Plan::new(
        &Paths::new(head, &index, &target),
        mode,
        workdir,
        &status,
        &index,
        (fs.ignore_case, fs.precompose_unicode),
    )?;
    check_same_names(
        entry_paths(&plan.result),
        "the index after the checkout",
        key,
        |_| true,
    )?;
    check_written_symlinks(&plan, fs.symlink)?;
    // Whatever `core.ignoreCase` says, the filesystem may take names for the same.
    let folded = |path: &BStr| fs_key(path, true, true);
    let global_paths = global_attributes::paths_in_worktree(repo, workdir, folded)?;
    let is_global = |path: &BStr| {
        let path = folded(path);
        global_paths
            .iter()
            .any(|step| *step == path || is_below(step.as_bstr(), path.as_bstr()))
    };
    check_global_attributes_kept(&plan, workdir, fs.symlink, &is_global)?;
    let Conversions {
        converter,
        filtered,
        rewritten,
    } = check_conversions(&quiet, workdir, &plan, fs.symlink, &drivers, run_drivers)?;
    if filtered.values().any(|driver| driver == "lfs") {
        check_lfs_config(repo, workdir, &plan, [&index, head, &target], is_clone)?;
    }
    // With Force, touched files that a driver converts are written again, as git writes them.
    if !rewritten.is_empty() {
        plan.writes
            .extend(rewritten.into_iter().map(|touched| Write {
                path: touched.path,
                id: touched.id,
                mode: touched.mode,
                clear: None,
            }));
        plan.writes.sort_by(|a, b| a.path.cmp(&b.path));
    }
    check_path_lengths(repo, workdir, &plan)?;
    if changes_attributes(&plan, &index, &is_global) {
        smudge_kept_entries(&mut plan, &status, &index);
    }
    for name in filtered.values() {
        read_driver(repo, &mut read_drivers, name.as_bstr())?;
    }

    let (outcome, written) = Apply {
        repo,
        workdir,
        plan: &plan,
        converter,
        filtered: &filtered,
        read_drivers: &read_drivers,
        runner,
        launch,
        recorded: recorded.as_ref(),
        how: Writing {
            symlinks: fs.symlink,
            replace: !is_clone,
        },
    }
    .run(progress)?;

    for (entry, path) in plan.result.entries_mut_with_paths() {
        if let Some(stat) = written.get(path) {
            entry.stat = *stat;
        }
    }
    write_index(repo, lock, plan.result, None)?;
    Ok(outcome)
}

/// The changes of a plan, which was checked, to the worktree.
struct Apply<'a, 'repo> {
    repo: &'a gix::Repository,
    workdir: &'a Path,
    plan: &'a Plan,
    /// The converter of the files to write.
    converter: Converter<'repo>,
    /// The files to write that a driver converts, with its name.
    filtered: &'a HashMap<BString, BString>,
    /// What the configuration says about the drivers in `filtered`.
    read_drivers: &'a HashMap<BString, Driver>,
    /// The drivers that run already.
    runner: Option<filter::Runner<'a>>,
    launch: Launcher<'a>,
    /// What was found in the worktree before anything was compared, where drivers may run.
    recorded: Option<&'a Recorded>,
    how: Writing,
}

impl Apply<'_, '_> {
    /// Run the filter drivers, then change the worktree, and return the metadata of the files
    /// written. An error other than [`Error::Write`] changed nothing. The index is left to the
    /// caller.
    fn run(
        self,
        progress: &mut dyn gix::DynNestedProgress,
    ) -> Result<(Outcome, HashMap<BString, Stat>), Error> {
        let Apply {
            repo,
            workdir,
            plan,
            mut converter,
            filtered,
            read_drivers,
            mut runner,
            launch,
            recorded,
            how,
        } = self;
        let mut outcome = Outcome::default();
        // Converted before the first change, so that a failure changes nothing.
        let temporary = if filtered.is_empty() {
            None
        } else {
            let temporary = filter::Temporary::create(repo.git_dir())?;
            let jobs: Vec<filter::Job<'_>> = plan
                .writes
                .iter()
                .filter_map(|write| {
                    let driver = filtered.get(&write.path)?;
                    Some((write, &read_drivers[driver]))
                })
                .enumerate()
                .map(|(index, (write, driver))| filter::Job {
                    path: write.path.as_bstr(),
                    blob: write.id,
                    driver,
                    output: temporary.file(index),
                })
                .collect();
            let mut load = |index: usize| -> Result<std::sync::Arc<[u8]>, Error> {
                let job = &jobs[index];
                let blob = repo
                    .find_blob(job.blob)
                    .map_err(Error::boxed(Error::Objects))?;
                let (data, _) = converter.convert_to_worktree(&blob.data, job.path)?;
                Ok(data.into())
            };
            let mut counter = progress.add_child("Filtering content".into());
            counter.init(Some(jobs.len()), gix::progress::count("files"));
            let results =
                launch
                    .runner(repo, &mut runner)?
                    .smudge_all(&jobs, &mut load, &mut counter)?;
            let mut outputs = HashMap::new();
            for (job, result) in jobs.iter().zip(results) {
                if let filter::Smudged::Unconverted(Some(failure)) = result {
                    outcome.unfiltered.push(PathError {
                        path: job.path.to_owned(),
                        error: std::io::Error::other(failure),
                    });
                }
                outputs.insert(job.path.to_owned(), job.output.clone());
            }
            Some((temporary, outputs))
        };

        let drivers_ran = runner.is_some();
        if let Some(runner) = runner {
            runner.finish()?;
        }
        if launch.should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        // Drivers ran, for as long as their downloads take: what the checkout changes must still be
        // as it was found.
        if let Some(recorded) = recorded.filter(|_| drivers_ran) {
            recorded.check(workdir, plan)?;
        }
        let converted = temporary.as_ref().map(|(_, outputs)| outputs);

        let mut files = progress.add_child("checkout".into());
        files.init(
            Some(plan.removals.len() + plan.writes.len()),
            gix::progress::count("files"),
        );

        remove_files(workdir, plan, &mut outcome, &mut files);
        // A directory that cannot be emptied stops the checkout before any file is written, as git
        // stops there; nothing after it is removed.
        for listing in &plan.replacements {
            if let Err(err) = empty_directory(workdir, listing) {
                return Err(Error::Write {
                    failed: vec![err],
                    not_removed: outcome.not_removed,
                });
            }
        }
        let (written, failed) = write_files(
            repo,
            &mut converter,
            converted,
            workdir,
            plan,
            how,
            &mut files,
        );
        outcome.files_written = written.len();
        if !failed.is_empty() {
            return Err(Error::Write {
                failed,
                not_removed: outcome.not_removed,
            });
        }
        Ok((outcome, written))
    }
}

fn entry_paths(state: &gix::index::State) -> impl Iterator<Item = &BStr> {
    state.entries().iter().map(|entry| entry.path(state))
}

/// The entries of `HEAD`, the index and the target tree, by path.
struct Paths<'a> {
    head: HashMap<&'a BStr, Tree>,
    /// The stage 0 entry of each path, or `None` if the path is unmerged.
    index: HashMap<&'a BStr, Option<&'a gix::index::Entry>>,
    target: HashMap<&'a BStr, &'a gix::index::Entry>,
    /// The paths of the index, in order.
    index_paths: BTreeSet<&'a BStr>,
    /// All paths, in the order of the index.
    all: BTreeSet<&'a BStr>,
}

impl<'a> Paths<'a> {
    fn new(
        head: &'a gix::index::State,
        index: &'a gix::index::State,
        target: &'a gix::index::State,
    ) -> Paths<'a> {
        let tree = |entry: &gix::index::Entry| Tree {
            id: entry.id,
            mode: entry.mode,
        };
        let head: HashMap<_, _> = head
            .entries()
            .iter()
            .map(|entry| (entry.path(head), tree(entry)))
            .collect();
        let mut current = HashMap::new();
        for entry in index.entries() {
            let stage_0 = (entry.stage_raw() == 0).then_some(entry);
            current.insert(entry.path(index), stage_0);
        }
        let target: HashMap<_, _> = target
            .entries()
            .iter()
            .map(|entry| (entry.path(target), entry))
            .collect();
        let all = head
            .keys()
            .chain(current.keys())
            .chain(target.keys())
            .copied()
            .collect();
        Paths {
            head,
            index_paths: current.keys().copied().collect(),
            index: current,
            target,
            all,
        }
    }

    fn target(&self, path: &BStr) -> Option<Tree> {
        self.target.get(path).map(|entry| Tree {
            id: entry.id,
            mode: entry.mode,
        })
    }

    fn current(&self, path: &BStr) -> Option<Current> {
        self.index.get(path).map(|entry| Current {
            entry: entry.map(|entry| Tree {
                id: entry.id,
                mode: entry.mode,
            }),
            intent_to_add: entry.is_some_and(|entry| entry.flags.contains(Flags::INTENT_TO_ADD)),
            assume_unchanged: entry.is_some_and(|entry| entry.flags.contains(Flags::ASSUME_VALID)),
        })
    }

    /// Whether the index has a stage 0 entry at `path`.
    fn is_staged(&self, path: &BStr) -> bool {
        matches!(self.index.get(path), Some(Some(_)))
    }

    /// Whether the index has an entry below the directory `path`.
    fn index_has_paths_below(&self, path: &BStr) -> bool {
        let mut prefix = BString::from(path);
        prefix.push(b'/');
        self.index_paths
            .range::<BStr, _>((Bound::Included(prefix.as_bstr()), Bound::Unbounded))
            .next()
            .is_some_and(|below| below.starts_with(&prefix))
    }
}

/// A file to write.
struct Write {
    path: BString,
    id: gix::ObjectId,
    /// The mode of the entry, which decides what is created.
    mode: EntryMode,
    /// A file or symbolic link that is in the way of a parent directory, to remove first.
    clear: Option<BString>,
}

/// A path of the index to remove from the worktree.
struct Removal {
    path: BString,
    /// The entry is a submodule (gitlink): its directory is removed if it is empty, and nothing
    /// in it is ever removed.
    gitlink: bool,
}

/// The changes to make, as paths relative to the worktree root, and the index to write.
struct Plan {
    /// Paths whose file, or for a submodule whose empty directory, is removed.
    removals: Vec<Removal>,
    /// Directories in the way of files to write, emptied and removed in this order after the
    /// removals, before any file is written.
    replacements: Vec<Listing>,
    /// Files to write.
    writes: Vec<Write>,
    /// The index after the checkout. Entries of written files get their file metadata once they
    /// are written.
    result: gix::index::State,
    /// With Force, files that the index has as the target tree has them and that are unchanged
    /// but were touched: their metadata differs from the index, and they are not racy. git
    /// writes them again, and gitperoxide leaves them only where they have what git would write.
    touched: Vec<Touched>,
}

/// A file of [`Plan::touched`].
struct Touched {
    path: BString,
    id: gix::ObjectId,
    mode: EntryMode,
}

/// What a path of the index or of `HEAD` was found to be in the worktree: a [`Worktree`] state,
/// or a directory, whose content decides the state only where it matters.
enum Found {
    State(Worktree),
    Directory,
}

type Decisions<'a> = BTreeMap<&'a BStr, (Decision, Option<BString>)>;

impl Plan {
    /// Decide what happens to each path, and refuse with [`Error::Unsupported`] or
    /// [`Error::LocalChanges`] if any path calls for it.
    fn new(
        paths: &Paths<'_>,
        mode: Mode,
        workdir: &Path,
        status: &HashMap<BString, Seen>,
        index: &gix::index::State,
        (ignore_case, precompose_unicode): (bool, bool),
    ) -> Result<Plan, Error> {
        // Paths of HEAD and the index first, since a new path may take the place of a removed
        // file whose name differs in case only, and the content of a directory at a new path
        // is judged by the decisions for the paths in it.
        let mut decisions: Decisions<'_> = BTreeMap::new();
        // Paths with a directory in the worktree, and the listings made of them.
        let mut directories: BTreeSet<&BStr> = BTreeSet::new();
        let mut listings: HashMap<&BStr, Listing> = HashMap::new();
        let mut new_paths = Vec::new();
        let mut touched = Vec::new();
        for &path in &paths.all {
            let current = paths.current(path);
            let head = paths.head.get(path).copied();
            let target = paths.target(path);
            // A symbolic link at the path itself counts as a file on Unix only. Elsewhere, it
            // blocks the path whatever the entry's mode: Windows removes links to files and to
            // directories in different ways.
            let at_path = |probe: Probe, present: Worktree| match probe {
                Probe::Missing => Worktree::Missing,
                Probe::File => present,
                Probe::Symlink if cfg!(unix) => present,
                _ => Worktree::Blocked,
            };
            let found = match current {
                Some(Current { entry: None, .. }) => {
                    Found::State(at_path(probe(workdir, path)?, Worktree::Modified))
                }
                Some(_) => match status.get(path) {
                    None => Found::State(Worktree::Unchanged),
                    Some(Seen::Fresh(fresh)) => {
                        let same_as_target = current.is_some_and(|current| current.holds(target));
                        let (state, is_touched) = classify_fresh(fresh, mode, same_as_target);
                        if is_touched {
                            let entry = paths.index[path].expect("a stage 0 entry");
                            touched.push(Touched {
                                path: path.to_owned(),
                                id: entry.id,
                                mode: entry.mode,
                            });
                        }
                        Found::State(state)
                    }
                    Some(Seen::Modified { .. } | Seen::IntentToAdd) => {
                        Found::State(Worktree::Modified)
                    }
                    Some(Seen::Removed) => match probe(workdir, path)? {
                        Probe::Missing => Found::State(Worktree::Missing),
                        Probe::Directory => Found::Directory,
                        _ => Found::State(Worktree::Blocked),
                    },
                    // A file where a symbolic link is expected, or the other way round, is a
                    // modification if the parents are directories.
                    Some(Seen::TypeChanged) => match probe(workdir, path)? {
                        Probe::Missing => Found::State(Worktree::Blocked),
                        Probe::Directory => Found::Directory,
                        found => Found::State(at_path(found, Worktree::Modified)),
                    },
                    Some(Seen::Other) => Found::State(Worktree::Blocked),
                },
                // A staged deletion. What the index has in its place explains what is found:
                // its files below a directory at the path, or its file at a parent, are not in
                // the way, as when the index already has the target's form.
                None if head.is_some() => match probe(workdir, path)? {
                    Probe::Directory if paths.index_has_paths_below(path) => {
                        Found::State(Worktree::Missing)
                    }
                    Probe::Directory => Found::Directory,
                    Probe::FileAtParent(parent) if paths.is_staged(parent.as_bstr()) => {
                        Found::State(Worktree::Missing)
                    }
                    found => Found::State(at_path(found, Worktree::Untracked)),
                },
                None => {
                    new_paths.push(path);
                    continue;
                }
            };
            let decision = match found {
                Found::State(mut worktree) => {
                    if !cfg!(unix)
                        && worktree != Worktree::Blocked
                        && matches!(probe(workdir, path)?, Probe::Symlink)
                    {
                        worktree = Worktree::Blocked;
                    }
                    decision::decide(mode, head, current, worktree, target)
                }
                Found::Directory => {
                    directories.insert(path);
                    let decide = |has_files| {
                        let worktree = Worktree::Directory { has_files };
                        decision::decide(mode, head, current, worktree, target)
                    };
                    // The directory is only listed where its content matters, and never where
                    // it is the directory of a submodule whose deletion is staged: git leaves
                    // it as it is, and nothing in a submodule is read.
                    if (is_gitlink(head) && current.is_none()) || decide(false) == decide(true) {
                        decide(false)
                    } else {
                        let listing = list_directory(workdir, path)?;
                        let has_files = listing
                            .items
                            .iter()
                            .any(|item| item.kind != ListedKind::Directory);
                        listings.insert(path, listing);
                        decide(has_files)
                    }
                }
            };
            decisions.insert(path, (decision, None));
        }

        let removed_by_key: HashMap<BString, &BStr> = if ignore_case {
            decisions
                .iter()
                .filter(|(_, (decision, _))| *decision == Decision::Remove)
                .map(|(path, _)| (fs_key(path, true, false), *path))
                .collect()
        } else {
            HashMap::new()
        };
        let mut checked_dirs = HashSet::new();
        for path in new_paths {
            let found = classify_new_path(
                workdir,
                path,
                mode,
                paths,
                &decisions,
                &removed_by_key,
                &mut checked_dirs,
                (ignore_case, precompose_unicode),
            )?;
            let new_gitlink = is_gitlink(paths.target(path));
            let (worktree, blocker) = match found {
                NewPath::State(worktree, blocker) => (worktree, blocker),
                // The directory of a new submodule is left as it is, as git leaves it; it is
                // neither listed nor replaced, and `check_new_gitlinks` checks what it holds.
                // Paths below it whose deletion is staged keep their own decision. A directory
                // found under another name only is refused, as git's result is not known.
                NewPath::Directory if new_gitlink => {
                    directories.insert(path);
                    if has_exact_name(workdir, path, precompose_unicode)? {
                        (Worktree::Directory { has_files: false }, None)
                    } else if mode == Mode::Safe {
                        (Worktree::Untracked, Some(path.to_owned()))
                    } else {
                        return Err(Error::Unsupported(format!(
                            "the submodule '{path}' where the worktree has a directory of \
                             another case"
                        )));
                    }
                }
                NewPath::Directory => {
                    directories.insert(path);
                    let listing = list_directory(workdir, path)?;
                    // Before Safe refuses, as an entry that is not one may look like a
                    // directory, and the directory like an empty one.
                    check_listed_kinds(&listing)?;
                    let has_files = listing.items.iter().any(|item| untracked(item, paths));
                    listings.insert(path, listing);
                    if mode == Mode::Safe {
                        keep_staged_deletions_below(path, paths, &mut decisions);
                    }
                    (Worktree::Directory { has_files }, None)
                }
            };
            let decision = decision::decide(mode, None, None, worktree, paths.target(path));
            decisions.insert(path, (decision, blocker));
        }

        check_removed_gitlinks(workdir, paths, &decisions)?;

        if mode == Mode::Safe {
            refuse_files_over_kept_paths(paths, &mut decisions);
        }
        check_new_gitlinks(workdir, paths, &decisions, precompose_unicode)?;

        // Directories in the way of files to write are replaced. With Safe, they hold no files
        // by now; the check is repeated so that no file is ever lost to a replacement. The
        // directory at a submodule's path is never replaced.
        let mut replacements = Vec::new();
        let written: Vec<&BStr> = decisions
            .iter()
            .filter(|(path, (decision, _))| {
                *decision == Decision::Write && !is_gitlink(paths.target(path))
            })
            .map(|(path, _)| *path)
            .collect();
        for path in written {
            let listing = match listings.remove(path) {
                Some(listing) => listing,
                None if is_directory(workdir, path)? => list_directory(workdir, path)?,
                None => continue,
            };
            directories.insert(path);
            check_replacement(&listing, mode)?;
            if mode == Mode::Safe
                && listing
                    .items
                    .iter()
                    .any(|item| loses(item, paths, &decisions))
            {
                decisions.insert(
                    path,
                    (Decision::Refuse(LocalChangeKind::WouldLoseUntracked), None),
                );
                continue;
            }
            replacements.push(listing);
        }

        for (path, (decision, _)) in &decisions {
            if let Decision::Unsupported(reason) = decision {
                return Err(Error::Unsupported(unsupported_reason(path, *reason)));
            }
        }
        let order = RefusalOrder::new(paths, &directories);
        let mut refused: Vec<((BString, bool, BString), LocalChange)> = Vec::new();
        for (path, (decision, blocker)) in &decisions {
            if let Decision::Refuse(kind) = decision {
                refused.push((
                    order.key(path, blocker.as_ref().map(|blocker| blocker.as_bstr())),
                    LocalChange {
                        path: blocker.clone().unwrap_or_else(|| (*path).to_owned()),
                        kind: *kind,
                    },
                ));
            }
        }
        // Stable, so that refusals of one path keep the order of the paths they come from.
        refused.sort_by(|(a, _), (b, _)| a.cmp(b));
        let mut changes: Vec<LocalChange> = Vec::new();
        for (_, change) in refused {
            if !changes.contains(&change) {
                changes.push(change);
            }
        }
        if !changes.is_empty() {
            return Err(Error::LocalChanges(changes));
        }

        let decisions_kept: HashMap<BString, Decision> = decisions
            .iter()
            .map(|(path, (decision, _))| ((*path).to_owned(), *decision))
            .collect();
        let mut result = gix::index::State::new(index.object_hash());
        let mut removals = Vec::new();
        let mut writes = Vec::new();
        for (path, (decision, blocker)) in decisions {
            let current = paths.index.get(path).copied().flatten();
            match decision {
                Decision::Keep => {
                    if let Some(entry) = current {
                        let stat = kept_stat(entry, status.get(path));
                        result.dangerously_push_entry(
                            stat,
                            entry.id,
                            entry.flags,
                            entry.mode,
                            path,
                        );
                    }
                }
                Decision::Write => {
                    let target = paths.target[path];
                    // An entry that does not change keeps its flags, such as assume-unchanged.
                    let flags = match current {
                        Some(entry)
                            if paths
                                .current(path)
                                .is_some_and(|current| current.entry == paths.target(path))
                                && !entry.flags.contains(Flags::INTENT_TO_ADD) =>
                        {
                            entry.flags
                        }
                        _ => target.flags,
                    };
                    result.dangerously_push_entry(
                        Stat::default(),
                        target.id,
                        flags,
                        target.mode,
                        path,
                    );
                    // Only a file or symbolic link at a parent needs clearing first; one at the
                    // path itself is removed when the file is written.
                    let clear = blocker.filter(|blocker| blocker.as_bstr() != path);
                    writes.push(Write {
                        path: path.to_owned(),
                        id: target.id,
                        mode: target.mode,
                        clear,
                    });
                }
                Decision::Remove => removals.push(Removal {
                    path: path.to_owned(),
                    gitlink: current.is_some_and(|entry| entry.mode == EntryMode::COMMIT),
                }),
                Decision::Refuse(_) | Decision::Unsupported(_) => {
                    unreachable!("refused before")
                }
            }
        }
        result.sort_entries();
        // Only files that stay as they are need checking.
        touched.retain(|touched: &Touched| {
            matches!(
                decisions_kept.get(touched.path.as_bstr()),
                Some(Decision::Keep)
            )
        });
        Ok(Plan {
            removals,
            replacements,
            writes,
            result,
            touched,
        })
    }
}

/// Whether `entry` is a submodule (gitlink).
fn is_gitlink(entry: Option<Tree>) -> bool {
    entry.is_some_and(|entry| entry.mode == EntryMode::COMMIT)
}

/// Refuse to write submodules (gitlinks) into the index where it has none at their path, whatever
/// `HEAD` has, and the worktree has a directory there holding anything that the checkout does
/// not remove:
/// a file, a symbolic link or a `.git`, at any depth, that is not the file of an index entry
/// that the checkout removes. git without `submodule.recurse` leaves such a directory as it is,
/// and what is in it is no longer shown as untracked. With `submodule.recurse` set in a
/// configuration that `repo` does not read (`git -c`, or a file the repository was opened
/// without), git updates the submodule instead, and refuses a directory without a repository of
/// its own, which keeps the untracked files visible. Whether a repository in the directory is at
/// the submodule's commit is not known without reading it, so every such directory is refused.
/// Off Unix, such a directory that is a reparse point is refused too. A checkout that is refused
/// for local changes anyway is left to that refusal, which changes nothing. Nothing in a `.git`
/// is read.
fn check_new_gitlinks(
    workdir: &Path,
    paths: &Paths<'_>,
    decisions: &Decisions<'_>,
    precompose_unicode: bool,
) -> Result<(), Error> {
    if decisions
        .values()
        .any(|(decision, _)| matches!(decision, Decision::Refuse(_)))
    {
        return Ok(());
    }
    for (&path, (decision, _)) in decisions {
        // `HEAD` does not count: a directory whose submodule's deletion is staged is shown as
        // untracked, and so is what is in it.
        let new_gitlink = *decision == Decision::Write
            && is_gitlink(paths.target(path))
            && !paths
                .index
                .get(path)
                .copied()
                .flatten()
                .is_some_and(|entry| entry.mode == EntryMode::COMMIT);
        if !new_gitlink {
            continue;
        }
        if !is_directory(workdir, path)? {
            continue;
        }
        // A directory found under another name only, as a filesystem that ignores case finds
        // `SUB` for `sub`, is not read for what it holds: git without `submodule.recurse`
        // leaves it as the submodule's, and what is in it is no longer shown as untracked.
        if !has_exact_name(workdir, path, precompose_unicode)? {
            return Err(Error::Unsupported(format!(
                "the submodule '{path}', which the index does not have, where the worktree has a \
                 directory of another case"
            )));
        }
        if !cfg!(unix)
            && is_reparse_point(
                &std::fs::symlink_metadata(worktree_path(workdir, path)?)
                    .map_err(Error::Worktree)?,
            )
        {
            return Err(Error::Unsupported(format!(
                "the directory at the path of the submodule '{path}', which the index does \
                 not have, is a reparse point"
            )));
        }
        if holds_what_stays(workdir, path, paths, decisions)? {
            return Err(Error::Unsupported(format!(
                "the submodule '{path}', which the index does not have, where the worktree \
                 has a directory with files that \
                 the checkout does not remove, as git updates the submodule if \
                 submodule.recurse is set in a configuration that is not visible here"
            )));
        }
    }
    Ok(())
}

/// Whether the directory `dir` holds, at any depth, something that the checkout leaves in it:
/// a `.git` of any kind, which is not entered, a reparse point, or a file or symbolic link
/// that is not the file of an index entry that the checkout removes.
fn holds_what_stays(
    workdir: &Path,
    dir: &BStr,
    paths: &Paths<'_>,
    decisions: &Decisions<'_>,
) -> Result<bool, Error> {
    for name in read_names(&worktree_path(workdir, dir)?).map_err(Error::Worktree)? {
        if is_git_dir_name(name.as_bstr()) {
            return Ok(true);
        }
        let path = join(dir, name.as_bstr());
        let metadata = std::fs::symlink_metadata(worktree_path(workdir, path.as_bstr())?)
            .map_err(Error::Worktree)?;
        if is_reparse_point(&metadata) {
            return Ok(true);
        }
        let stays = if metadata.is_dir() {
            holds_what_stays(workdir, path.as_bstr(), paths, decisions)?
        } else {
            !paths.is_staged(path.as_bstr())
                || !matches!(decisions.get(path.as_bstr()), Some((Decision::Remove, _)))
        };
        if stays {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Refuse to remove submodules (gitlinks) that gitperoxide does not handle: where the target
/// tree has a path below a submodule of the index that it removes, git writes into the
/// submodule's directory if it cannot remove it, so its directory must be missing or empty, and
/// be the directory of a submodule of `HEAD` (a submodule only the index has is refused, as its
/// directory holds what its own repository tracks). Emptiness is read one level deep, without
/// entering anything. Off Unix, a removed submodule's directory that is a reparse point is
/// refused too, as the standard library may take it for an empty directory.
fn check_removed_gitlinks(
    workdir: &Path,
    paths: &Paths<'_>,
    decisions: &Decisions<'_>,
) -> Result<(), Error> {
    for (&path, (decision, _)) in decisions {
        let removed_gitlink = *decision == Decision::Remove
            && paths
                .index
                .get(path)
                .copied()
                .flatten()
                .is_some_and(|entry| entry.mode == EntryMode::COMMIT);
        if !removed_gitlink {
            continue;
        }
        if !cfg!(unix) {
            match std::fs::symlink_metadata(worktree_path(workdir, path)?) {
                Ok(metadata) if is_reparse_point(&metadata) => {
                    return Err(Error::Unsupported(format!(
                        "the directory of the submodule '{path}' to remove is a reparse point"
                    )));
                }
                _ => {}
            }
        }
        let mut prefix = BString::from(path);
        prefix.push(b'/');
        let target_below = decisions
            .range::<BStr, _>((Bound::Included(prefix.as_bstr()), Bound::Unbounded))
            .take_while(|(below, _)| below.starts_with(&prefix))
            .any(|(below, _)| paths.target.contains_key(*below));
        if !target_below {
            continue;
        }
        let of_head = paths
            .head
            .get(path)
            .is_some_and(|head| head.mode == EntryMode::COMMIT);
        let allowed = match probe(workdir, path)? {
            Probe::Missing => true,
            Probe::Directory => {
                of_head
                    && std::fs::read_dir(worktree_path(workdir, path)?)
                        .map_err(Error::Worktree)?
                        .next()
                        .is_none()
            }
            _ => false,
        };
        if !allowed {
            return Err(Error::Unsupported(format!(
                "the submodule '{path}', below which the target tree has a path, where the \
                 worktree has something at its path"
            )));
        }
    }
    Ok(())
}

/// Whether the listed `item` in a directory at a new file's path is something that removing the
/// directory would lose and that git reports as such: anything but a directory and the file of
/// a staged entry that is not intent-to-add. Staged entries there are refused by
/// [`refuse_files_over_kept_paths`] for themselves, and [`loses`] checks again what is removed.
fn untracked(item: &Listed, paths: &Paths<'_>) -> bool {
    match item.kind {
        ListedKind::Directory => is_git_dir_name(split_parent(item.path.as_bstr()).1),
        _ => {
            let path = item.path.as_bstr();
            !paths.is_staged(path)
                || paths
                    .current(path)
                    .is_some_and(|current| current.intent_to_add)
        }
    }
}

/// Whether removing the listed `item` with its directory would lose something: anything but a
/// directory and the file of an index entry that the checkout removes, or refuses to change for
/// a reason of its own. Ignored files count, as gitperoxide does not tell them apart, and so do
/// directories named `.git`, which may be repositories.
fn loses(item: &Listed, paths: &Paths<'_>, decisions: &Decisions<'_>) -> bool {
    match item.kind {
        ListedKind::Directory => is_git_dir_name(split_parent(item.path.as_bstr()).1),
        _ => {
            !paths.is_staged(item.path.as_bstr())
                || !matches!(
                    decisions.get(item.path.as_bstr()),
                    Some((Decision::Remove | Decision::Refuse(_), _))
                )
        }
    }
}

/// With Safe, a staged deletion below the directory `dir`, which the target tree replaces by a
/// file, is not refused for the file left in the worktree: git reports that file as one the
/// directory would lose, and so does the decision for `dir`.
fn keep_staged_deletions_below(dir: &BStr, paths: &Paths<'_>, decisions: &mut Decisions<'_>) {
    for (path, (decision, _)) in decisions.iter_mut() {
        let below =
            path.len() > dir.len() && path.starts_with(dir.as_bytes()) && path[dir.len()] == b'/';
        if below
            && paths.head.contains_key(*path)
            && !paths.index.contains_key(*path)
            && matches!(decision, Decision::Refuse(_))
        {
            *decision = Decision::Keep;
        }
    }
}

/// With Safe, refuse kept index entries that would be a file and a directory at once with the
/// other paths of the index after the checkout (kept entries, and the target's entries of paths
/// not kept): the file `P` and a path below `P/`.
///
/// git drops such staged entries, and their files: a staged `s` where the target adds `s/x`,
/// or a staged `s/x`, or `d/y` where the target replaces `d/x` by the file `d`. They are refused
/// as git refuses a staged change it would overwrite, or as not up to date for an intent-to-add
/// entry, as git says for that.
fn refuse_files_over_kept_paths(paths: &Paths<'_>, decisions: &mut Decisions<'_>) {
    let result: BTreeSet<&BStr> = decisions
        .iter()
        .filter(|(path, (decision, _))| match decision {
            Decision::Keep => paths.is_staged(path),
            Decision::Write => true,
            // The target's entry, once the refusal is resolved.
            Decision::Refuse(_) => paths.target.contains_key(*path),
            _ => false,
        })
        .map(|(path, _)| *path)
        .collect();
    let has_below = |path: &BStr| {
        let mut prefix = BString::from(path);
        prefix.push(b'/');
        result
            .range::<BStr, _>((Bound::Included(prefix.as_bstr()), Bound::Unbounded))
            .next()
            .is_some_and(|below| below.starts_with(&prefix))
    };
    let conflicting: Vec<&BStr> = result
        .iter()
        .copied()
        .filter(|path| matches!(decisions[path].0, Decision::Keep))
        .filter(|path| {
            has_below(path)
                || path_and_parents(path).any(|(name, is_dir)| is_dir && result.contains(name))
        })
        .collect();
    for path in conflicting {
        let kind = match paths.current(path) {
            Some(current) if current.intent_to_add => LocalChangeKind::NotUpToDate,
            _ => LocalChangeKind::WouldOverwrite,
        };
        decisions.insert(path, (Decision::Refuse(kind), None));
    }
}

/// The order of refused paths, as git checks them: the order of the index, except that where a
/// name `P` is a file in `HEAD` or the target tree and a directory in `HEAD`, the index, the
/// target tree or the worktree, the paths below `P/` come at the place of `P`, before `P`
/// itself. (`P.txt` sorts before `P/x` by bytes, but git reports `P/x` first.)
struct RefusalOrder<'a> {
    groups: HashSet<&'a BStr>,
}

impl<'a> RefusalOrder<'a> {
    fn new(paths: &Paths<'a>, directories: &BTreeSet<&'a BStr>) -> RefusalOrder<'a> {
        let dirs: HashSet<&BStr> = paths
            .all
            .iter()
            .flat_map(|path| path_and_parents(path))
            .filter(|(_, is_dir)| *is_dir)
            .map(|(dir, _)| dir)
            .chain(directories.iter().copied())
            .collect();
        let groups = paths
            .head
            .keys()
            .chain(paths.target.keys())
            .copied()
            .filter(|path| dirs.contains(path))
            .collect();
        RefusalOrder { groups }
    }

    /// The key to sort the refusal of `path` by. A `blocker` in the way of `path` that is such a
    /// name `P` comes where `P` does, as git reports it when it checks `P`.
    fn key(&self, path: &BStr, blocker: Option<&BStr>) -> (BString, bool, BString) {
        let path = match blocker {
            Some(blocker) if self.groups.contains(blocker) => blocker,
            _ => path,
        };
        match path_and_parents(path).find(|(name, _)| self.groups.contains(name)) {
            Some((group, _)) => (group.to_owned(), group == path, path.to_owned()),
            None => (path.to_owned(), true, path.to_owned()),
        }
    }
}

/// How a file that gix-status found unchanged ([`Seen::Fresh`]) counts for the decision of its
/// path, and whether it is a touched file ([`Plan::touched`]) to check once the conversions of
/// the checkout are known. `same_as_target` tells whether the target tree has the path as the
/// index has it.
///
/// - With [`Mode::Force`] and the path the same in the target tree: unchanged, as git compares
///   the content of a racy file and keeps it, and writes a file whose metadata changed again;
///   gitperoxide keeps such a touched file only if git would write the same bytes.
/// - Otherwise: unchanged if the file can be made again from its blob or converts to it, changed
///   if not ([`Fresh::reproducible`]).
fn classify_fresh(fresh: &Fresh, mode: Mode, same_as_target: bool) -> (Worktree, bool) {
    if mode == Mode::Force && same_as_target {
        (Worktree::Unchanged, !fresh.racy)
    } else if fresh.reproducible {
        (Worktree::Unchanged, false)
    } else {
        (Worktree::Modified, false)
    }
}

/// The file metadata of a kept entry: refreshed if the file is unchanged but the metadata is
/// outdated, and with the size set to zero ("smudged", as git does) if the file was changed in
/// a way the metadata does not show, so that `git status` keeps showing the change after the new
/// index is written. Entries marked assume-unchanged keep outdated metadata, as with git, but
/// are smudged all the same: git smudges them too, and without it a later checkout would not
/// see the change once the mark is cleared.
///
/// A file that is unchanged only once converted, such as one whose line endings were changed,
/// keeps its outdated metadata; one of another size is not even compared where it is kept. `git
/// status` then compares its content and does not show it. `git switch` records the new metadata.
/// A racy file that cannot be made again from its blob, such as one to which a filter driver
/// applies, is smudged: gix-status compared it without the conversion that makes it so, which git
/// applies. Where the checkout changes `.gitattributes`, kept entries may be smudged on top of
/// this ([`smudge_kept_entries`]).
fn kept_stat(entry: &gix::index::Entry, seen: Option<&Seen>) -> Stat {
    match seen {
        Some(Seen::Modified { smudge: true, .. }) => Stat {
            size: 0,
            ..entry.stat
        },
        // gix-status compared the file without what makes it not reproducible (a filter
        // driver, `working-tree-encoding`, an expanded `$Id$`), which git applies when it
        // compares a racy entry and smudges it if the file differs. Without the size, `git
        // status` compares the content once the entry is no longer racy.
        Some(Seen::Fresh(fresh)) if fresh.racy && !fresh.reproducible => Stat {
            size: 0,
            ..entry.stat
        },
        Some(Seen::Fresh(fresh))
            if fresh.reproducible && !entry.flags.contains(Flags::ASSUME_VALID) =>
        {
            fresh.stat
        }
        _ => entry.stat,
    }
}

/// Whether the checkout writes, removes or replaces a `.gitattributes`, which may change how the
/// files it keeps are converted: the index after the checkout has other `.gitattributes`
/// entries (path and id) than the current index, or one is among the files removed, written or
/// cleared out of the way, or in a directory that is replaced. The same goes for the global
/// attribute file, if it is in the worktree: `is_global` tells whether a path leads to it.
fn changes_attributes(
    plan: &Plan,
    index: &gix::index::State,
    is_global: &dyn Fn(&BStr) -> bool,
) -> bool {
    let is_attributes = |path: &BStr| split_parent(path).1 == ".gitattributes" || is_global(path);
    let entries = |state: &gix::index::State| -> BTreeSet<(BString, gix::ObjectId)> {
        state
            .entries()
            .iter()
            .filter(|entry| is_attributes(entry.path(state)))
            .map(|entry| (entry.path(state).to_owned(), entry.id))
            .collect()
    };
    entries(index) != entries(&plan.result)
        || plan
            .removals
            .iter()
            .any(|removal| is_attributes(removal.path.as_bstr()))
        || plan.writes.iter().any(|write| {
            is_attributes(write.path.as_bstr())
                || write
                    .clear
                    .as_ref()
                    .is_some_and(|clear| is_attributes(clear.as_bstr()))
        })
        || plan.replacements.iter().any(|listing| {
            listing
                .items
                .iter()
                .any(|item| is_attributes(item.path.as_bstr()))
        })
}

/// Smudge the kept entries of files that a change of `.gitattributes` may have changed: those
/// that gix-status found unchanged with outdated metadata, and those that are racy (record a
/// modification time in or after the second the index was written). gix-status compared them
/// with the attributes from before the checkout; git compares racy entries with the new
/// attributes when it writes the index, and leaves the metadata of the others. Smudging makes
/// `git status` compare their content, so that no change is hidden. Entries of files that are
/// missing, and of submodules, are left.
fn smudge_kept_entries(
    plan: &mut Plan,
    status: &HashMap<BString, Seen>,
    index: &gix::index::State,
) {
    let written: HashSet<BString> = plan.writes.iter().map(|write| write.path.clone()).collect();
    let timestamp = index.timestamp().unix_seconds();
    for (entry, path) in plan.result.entries_mut_with_paths() {
        if written.contains(path) || entry.mode == EntryMode::COMMIT {
            continue;
        }
        let racy = i64::from(entry.stat.mtime.secs) >= timestamp;
        let smudge = match status.get(path) {
            Some(Seen::Fresh(_)) => true,
            None | Some(Seen::Modified { .. }) => racy,
            _ => false,
        };
        if smudge {
            entry.stat.size = 0;
        }
    }
}

fn unsupported_reason(path: &BStr, reason: decision::Unsupported) -> String {
    use decision::Unsupported as U;
    match reason {
        U::Blocked => format!(
            "'{path}' is blocked in the worktree: something other than a file is at it, or \
             something other than a directory at one of its parents"
        ),
        U::IntentToAddWithEmptyHead => format!(
            "'{path}' is added with intent-to-add, and the tree of HEAD has it as an empty file"
        ),
        U::IntentToAddWithEmptyTarget => format!(
            "'{path}' is added with intent-to-add, and the target tree has it as an empty file"
        ),
        U::Unmerged => format!("the unmerged path '{path}'"),
        U::TouchedAndConvertedOtherwise => format!(
            "'{path}', which is unchanged but was touched, so that git writes it again, has other \
             bytes than git would write"
        ),
    }
}

/// The checks of [`update()`] that do not depend on the target tree, for `index` and `head`.
pub(crate) fn check_before(
    repo: &gix::Repository,
    index: &gix::index::State,
    head: &gix::index::State,
    mode: Mode,
) -> Result<(), Error> {
    check_repository(repo)?;
    for (state, what) in [(index, "index"), (head, "tree of HEAD")] {
        if state.is_sparse() {
            return Err(Error::Unsupported(format!("a sparse {what}")));
        }
    }
    if mode == Mode::Safe && index.entries().iter().any(|entry| entry.stage_raw() != 0) {
        return Err(Error::Unmerged);
    }
    let fs = repo
        .filesystem_options()
        .map_err(Error::boxed(Error::Status))?;
    let symlinks_setting = repo.config_snapshot().boolean("core.symlinks");
    for (state, what) in [(index, "index"), (head, "tree of HEAD")] {
        check_entries(state, what, fs.executable_bit, symlinks_setting)?;
    }
    check_recurse(repo, [index, head, head])
}

/// Refuse repository configuration that the checkout does not handle: a repository that gix
/// does not fully trust, conversion settings and attribute files outside the worktree that git
/// reads in another way than gix, and states of the repository that are not supported.
pub(crate) fn check_repository(repo: &gix::Repository) -> Result<(), Error> {
    check_permissions_and_format(repo)?;
    let config = repo.config_snapshot();
    convert::check_conversion_settings(&config)?;
    convert::check_attribute_tree(&config)?;
    convert::check_attribute_source_variable(std::env::var_os("GIT_ATTR_SOURCE").as_deref())?;
    global_attributes::check(repo)?;
    if config.boolean("core.sparseCheckout").unwrap_or(false) {
        return Err(Error::Unsupported(
            "sparse checkout (core.sparseCheckout)".into(),
        ));
    }
    Ok(())
}

/// The part of [`check_repository()`] that matters for whatever is written into the git directory:
/// a repository that gix does not fully trust, files with other permissions than the umask gives,
/// and objects in two formats.
pub(crate) fn check_permissions_and_format(repo: &gix::Repository) -> Result<(), Error> {
    convert::check_trust(repo)?;
    let config = repo.config_snapshot();
    if config.string("extensions.compatObjectFormat").is_some() {
        return Err(Error::Unsupported(
            "repositories with extensions.compatObjectFormat".into(),
        ));
    }
    crate::git_config::check_shared_repository(&config).map_err(Error::Unsupported)
}

/// Refuse entries the checkout does not handle. `what` names the index. `executable_bit` is
/// `core.fileMode` (true if unset), `symlinks_setting` is `core.symlinks` if it is set.
///
/// Off Unix, gix reads every file as not executable, and creates a symbolic link in one of two
/// ways depending on what its target is, so executable files and symbolic links are only
/// handled where git does not create them either: with `core.fileMode` and `core.symlinks`
/// false. Without a `core.symlinks` setting, gix takes it as false there, where Git for Windows
/// may create symbolic links, depending on its environment.
fn check_entries(
    index: &gix::index::State,
    what: &str,
    executable_bit: bool,
    symlinks_setting: Option<bool>,
) -> Result<(), Error> {
    for entry in index.entries() {
        let path = entry.path(index);
        if entry.flags.contains(Flags::SKIP_WORKTREE) {
            return Err(Error::Unsupported(format!(
                "'{path}' is marked skip-worktree"
            )));
        }
        match entry.mode {
            EntryMode::FILE => {}
            EntryMode::FILE_EXECUTABLE => {
                if !cfg!(unix) && executable_bit {
                    return Err(Error::Unsupported(format!(
                        "the executable file '{path}' in the {what} with core.fileMode true on \
                         this platform"
                    )));
                }
            }
            EntryMode::SYMLINK => {
                if !cfg!(unix) && symlinks_setting != Some(false) {
                    let setting = match symlinks_setting {
                        Some(_) => "with core.symlinks true",
                        None => "without a core.symlinks setting",
                    };
                    return Err(Error::Unsupported(format!(
                        "the symbolic link '{path}' in the {what} {setting} on this platform"
                    )));
                }
                if !is_plain_link_name(path) {
                    return Err(Error::Unsupported(format!(
                        "the symbolic link '{path}' in the {what}, whose name starts with '.' \
                         or has '~' or characters other than ASCII"
                    )));
                }
            }
            EntryMode::COMMIT => {}
            _ => {
                return Err(Error::Unsupported(format!(
                    "'{path}' in the {what} has mode {:o}; only regular files (100644), \
                     executable files (100755), symbolic links (120000) and submodules \
                     (160000) are supported",
                    entry.mode.bits()
                )));
            }
        }
    }
    Ok(())
}

/// Refuse submodules among `states` while `submodule.recurse` is set to anything but false: git
/// then updates the content of submodules, which gitperoxide never does. A value that is not a
/// boolean is refused too, as git fails on it.
fn check_recurse(repo: &gix::Repository, states: [&gix::index::State; 3]) -> Result<(), Error> {
    if gitlinks(states).is_empty() {
        return Ok(());
    }
    match repo.config_snapshot().try_boolean("submodule.recurse") {
        Ok(None | Some(false)) => {}
        Ok(Some(true)) => {
            return Err(Error::Unsupported(
                "submodules with submodule.recurse set".into(),
            ));
        }
        Err(_) => {
            return Err(Error::Unsupported(
                "submodules with a submodule.recurse value that is not a boolean".into(),
            ));
        }
    }
    Ok(())
}

fn gitlinks(states: [&gix::index::State; 3]) -> Vec<&BStr> {
    states
        .into_iter()
        .flat_map(|state| {
            state
                .entries()
                .iter()
                .filter(|entry| entry.mode == EntryMode::COMMIT)
                .map(|entry| entry.path(state))
        })
        .collect()
}

/// Refuse submodules (gitlinks, `160000`) that the checkout does not handle, among `states` (the
/// target tree, the index with all its stages, and `HEAD`):
///
/// - a gitlink among the unmerged entries of the index.
/// - a gitlink whose path, or a path whose parent, differs from another path of `states` only
///   in case or Unicode composition (`Sub` and `sub`), whatever `core.ignoreCase` and
///   `core.precomposeUnicode` say.
fn check_gitlinks(states: [&gix::index::State; 3]) -> Result<(), Error> {
    let gitlinks = gitlinks(states);
    if gitlinks.is_empty() {
        return Ok(());
    }
    let [_, index, _] = states;
    if let Some(entry) = index
        .entries()
        .iter()
        .find(|entry| entry.stage_raw() != 0 && entry.mode == EntryMode::COMMIT)
    {
        return Err(Error::Unsupported(format!(
            "the unmerged submodule '{}'",
            entry.path(index)
        )));
    }
    let key = |name: &BStr| fs_key(name, true, true);
    let mut names: HashMap<BString, HashSet<&BStr>> = HashMap::new();
    for state in states {
        for path in entry_paths(state) {
            for (name, _) in path_and_parents(path) {
                names.entry(key(name)).or_default().insert(name);
            }
        }
    }
    for gitlink in gitlinks {
        if let Some(other) = names[&key(gitlink)].iter().find(|name| **name != gitlink) {
            return Err(Error::Unsupported(format!(
                "the submodule '{gitlink}' and '{other}', which a filesystem may take for the \
                 same path"
            )));
        }
    }
    Ok(())
}

/// Whether the last component of the symbolic link `path` is a name that no filesystem can take
/// for one that git reads from the worktree, such as `.gitattributes`, `.gitignore` or
/// `.mailmap`: git does not follow symbolic links of those names, and gix may.
///
/// Names that start with `.` or have `~` or characters other than ASCII are refused. That covers
/// the names git checks for, and their variants in case, with the code points HFS+ ignores, and
/// as NTFS short names, without reproducing git's checks.
fn is_plain_link_name(path: &BStr) -> bool {
    let (_, name) = split_parent(path);
    !name.starts_with(b".") && !name.contains(&b'~') && name.is_ascii()
}

/// Refuse `.gitattributes` files that git reads in another way than gix
/// ([`convert::content_problem`]): the blobs of `states` (the target tree and the index), and the
/// files in the worktree, in the root and in each parent directory of a path of `states`, whether
/// the index has a `.gitattributes` there or not. They decide how the files to write are
/// converted, and whether files are changed.
pub(crate) fn check_attribute_files(
    repo: &gix::Repository,
    workdir: &Path,
    states: &[&gix::index::State],
) -> Result<(), Error> {
    check_attribute_blobs(repo, states)?;
    let paths = states.iter().flat_map(|state| entry_paths(state));
    check_worktree_attribute_files(workdir, &directories(paths))
}

/// The directories of `paths` at any level, with the root as an empty path.
pub(crate) fn directories<'a>(paths: impl IntoIterator<Item = &'a BStr>) -> BTreeSet<&'a BStr> {
    let mut dirs = BTreeSet::new();
    dirs.insert("".into());
    for path in paths {
        dirs.extend(
            path_and_parents(path)
                .filter(|(_, is_dir)| *is_dir)
                .map(|(dir, _)| dir),
        );
    }
    dirs
}

/// The part of [`check_attribute_files()`] for the blobs of `states`.
pub(crate) fn check_attribute_blobs(
    repo: &gix::Repository,
    states: &[&gix::index::State],
) -> Result<(), Error> {
    let mut blobs: BTreeMap<&BStr, BTreeSet<gix::ObjectId>> = BTreeMap::new();
    for state in states {
        for entry in state.entries() {
            let path = entry.path(state);
            let is_blob = convert::mode_to_read(entry.mode) == EntryMode::FILE;
            if is_blob && split_parent(path).1 == ".gitattributes" {
                blobs.entry(path).or_default().insert(entry.id);
            }
        }
    }
    for (path, ids) in blobs {
        for id in ids {
            let header = repo.find_header(id).map_err(Error::boxed(Error::Objects))?;
            let problem = match convert::size_problem(header.size()) {
                Some(problem) => Some(problem),
                None => convert::content_problem(
                    &repo
                        .find_blob(id)
                        .map_err(Error::boxed(Error::Objects))?
                        .data,
                ),
            };
            if let Some(problem) = problem {
                return Err(Error::Unsupported(format!(
                    "the blob of '{path}' {problem}"
                )));
            }
        }
    }
    Ok(())
}

/// The part of [`check_attribute_files()`] for the files in the directories `dirs` of the worktree.
pub(crate) fn check_worktree_attribute_files(
    workdir: &Path,
    dirs: &BTreeSet<&BStr>,
) -> Result<(), Error> {
    for dir in dirs {
        let name = attributes_path(dir);
        let file = worktree_path(workdir, name.as_bstr())?;
        let metadata = match std::fs::symlink_metadata(&file) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(err) if is_absent(&err) => continue,
            Err(err) => return Err(Error::Worktree(err)),
        };
        let problem = match convert::size_problem(metadata.len()) {
            Some(problem) => Some(problem),
            None => convert::content_problem(&std::fs::read(&file).map_err(Error::Worktree)?),
        };
        if let Some(problem) = problem {
            return Err(Error::Unsupported(format!(
                "'{name}' in the worktree {problem}"
            )));
        }
    }
    Ok(())
}

/// The path of the `.gitattributes` in the directory `dir` (the root if empty).
pub(crate) fn attributes_path(dir: &BStr) -> BString {
    if dir.is_empty() {
        BString::from(".gitattributes")
    } else {
        let mut name = BString::from(dir);
        name.extend_from_slice(b"/.gitattributes");
        name
    }
}

/// Refuse a `.gitattributes` in the worktree that is a symbolic link, in the root or in a parent
/// directory of a path of `states`. gix reads attributes through it, git does not, so the two
/// would differ on whether a file is converted or changed.
pub(crate) fn check_attribute_links(
    workdir: &Path,
    states: &[&gix::index::State],
) -> Result<(), Error> {
    let paths = states.iter().flat_map(|state| entry_paths(state));
    check_attribute_links_in(workdir, &directories(paths))
}

/// As [`check_attribute_links()`], for the directories `dirs`.
pub(crate) fn check_attribute_links_in(
    workdir: &Path,
    dirs: &BTreeSet<&BStr>,
) -> Result<(), Error> {
    for dir in dirs {
        let name = attributes_path(dir);
        match std::fs::symlink_metadata(worktree_path(workdir, name.as_bstr())?) {
            Ok(metadata) if metadata.is_symlink() => {
                return Err(Error::Unsupported(format!(
                    "'{name}' in the worktree is a symbolic link, which gix follows to read \
                     attributes and git does not"
                )));
            }
            Ok(_) => {}
            Err(err) if is_absent(&err) => {}
            Err(err) => return Err(Error::Worktree(err)),
        }
    }
    Ok(())
}

/// Refuse to create a symbolic link at a path that a filesystem may store as the same as a
/// parent directory of another path of the checkout (as [`may_be_same_dir`] predicts it,
/// whatever `core.ignoreCase` and `core.precomposeUnicode` say): writing that path would go
/// through the link, possibly out of the worktree. `symlinks` is `core.symlinks`; without it,
/// links are written as regular files.
fn check_written_symlinks(plan: &Plan, symlinks: bool) -> Result<(), Error> {
    if !symlinks {
        return Ok(());
    }
    let links: Vec<&BStr> = plan
        .writes
        .iter()
        .filter(|write| write.mode == EntryMode::SYMLINK)
        .map(|write| write.path.as_bstr())
        .collect();
    if links.is_empty() {
        return Ok(());
    }
    let dirs: BTreeSet<&BStr> = plan
        .writes
        .iter()
        .map(|write| write.path.as_bstr())
        .chain(entry_paths(&plan.result))
        .flat_map(path_and_parents)
        .filter(|(_, is_dir)| *is_dir)
        .map(|(dir, _)| dir)
        .collect();
    for link in links {
        if let Some(dir) = dirs.iter().find(|dir| may_be_same_dir(link, dir)) {
            return Err(Error::Unsupported(format!(
                "the symbolic link '{link}' and the directory '{dir}', which a filesystem may \
                 store as the same path"
            )));
        }
    }
    Ok(())
}

/// Refuse `paths` with two paths that the filesystem would treat as the same path (as `key`
/// predicts it), or a file and a directory that it would treat as the same, unless `concerns`
/// holds for neither name. `what` names the paths.
fn check_same_names<'a>(
    paths: impl Iterator<Item = &'a BStr>,
    what: &str,
    key: impl Fn(&BStr) -> BString,
    concerns: impl Fn(&BStr) -> bool,
) -> Result<(), Error> {
    let mut names: HashMap<BString, (&BStr, bool)> = HashMap::new();
    for path in paths {
        for (name, is_dir) in path_and_parents(path) {
            match names.insert(key(name), (name, is_dir)) {
                Some((other, other_is_dir))
                    if (other != name || other_is_dir != is_dir)
                        && (concerns(name) || concerns(other)) =>
                {
                    return Err(Error::Unsupported(format!(
                        "{what} has both '{other}' and '{name}', which are the same path in this worktree"
                    )));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Refuse changes between a file and a directory that gitperoxide does not handle, among
/// `states` (the target tree, the index with all its stages, and `HEAD`):
///
/// - a file and a directory whose names differ in bytes but are the same once lowercased and
///   precomposed (`Foo` and `foo/bar`), whatever `core.ignoreCase` and
///   `core.precomposeUnicode` say: git's result depends on `core.ignoreCase`, while the
///   filesystem may fold case either way, and the content of the directory would be matched with
///   the index by bytes. Names that a filesystem folds in other ways (`ſ` and `s`) are taken as
///   different names, which is what git does on such filesystems, whatever `core.ignoreCase` says.
/// - a name that is a file in one and a directory in another, where the index has unmerged
///   entries at that name or below it.
///
/// The name is reported as the first of `states` has it.
fn check_file_directory_changes(states: [&gix::index::State; 3]) -> Result<(), Error> {
    let key = |name: &BStr| fs_key(name, true, true);
    let mut files: HashMap<BString, HashSet<&BStr>> = HashMap::new();
    let mut dirs: HashMap<BString, HashSet<&BStr>> = HashMap::new();
    for state in states {
        for path in entry_paths(state) {
            for (name, is_dir) in path_and_parents(path) {
                let names = if is_dir { &mut dirs } else { &mut files };
                names.entry(key(name)).or_default().insert(name);
            }
        }
    }
    for state in states {
        for path in entry_paths(state) {
            for (name, is_dir) in path_and_parents(path) {
                let other_kind = if is_dir { &files } else { &dirs };
                let others = other_kind.get(&key(name));
                if others.is_some_and(|others| others.iter().any(|other| *other != name)) {
                    return Err(Error::Unsupported(format!(
                        "'{name}' changes between a file and a directory of another name that \
                         a filesystem may take for it"
                    )));
                }
            }
        }
    }
    let [_, index, _] = states;
    let unmerged: Vec<&BStr> = index
        .entries()
        .iter()
        .filter(|entry| entry.stage_raw() != 0)
        .map(|entry| entry.path(index))
        .collect();
    for path in unmerged {
        for (name, _) in path_and_parents(path) {
            let key = key(name);
            let changes = files.get(&key).is_some_and(|names| names.contains(name))
                && dirs.get(&key).is_some_and(|names| names.contains(name));
            if changes {
                return Err(Error::Unsupported(format!(
                    "'{name}' changes between a file and a directory, and the index has \
                     unmerged entries there"
                )));
            }
        }
    }
    Ok(())
}

/// The name under which the filesystem stores `path`, as far as gitperoxide predicts it.
fn fs_key(path: &BStr, ignore_case: bool, precompose_unicode: bool) -> BString {
    let mut name: Cow<'_, BStr> = Cow::Borrowed(path);
    if precompose_unicode {
        name = gix::utils::str::precompose_bstr(name);
    }
    if ignore_case {
        name = Cow::Owned(match name.to_str() {
            Ok(text) => text.to_lowercase().into(),
            Err(_) => name.to_ascii_lowercase().into(),
        });
    }
    name.into_owned()
}

/// Whether a filesystem may store the names `a` and `b` as one: they are equal ignoring ASCII
/// case, or one of them has other characters, whose folding differs between filesystems.
fn may_be_same_name(a: &[u8], b: &[u8]) -> bool {
    a.eq_ignore_ascii_case(b) || !a.is_ascii() || !b.is_ascii()
}

/// Whether a filesystem may store the directories `a` and `b` (without trailing `/`) as one.
fn may_be_same_dir(a: &BStr, b: &BStr) -> bool {
    if a.is_empty() || b.is_empty() {
        return a.is_empty() && b.is_empty();
    }
    let (a, b): (Vec<_>, Vec<_>) = (a.split_str("/").collect(), b.split_str("/").collect());
    a.len() == b.len() && a.iter().zip(&b).all(|(a, b)| may_be_same_name(a, b))
}

/// Whether `name` folds to `.gitattributes` when the code points that case-insensitive HFS+
/// ignores are left out and each character's case is folded, as a filesystem may store it.
fn may_be_gitattributes(name: &BStr) -> bool {
    let Ok(name) = name.to_str() else {
        return false;
    };
    // The code points HFS+ ignores when comparing names, as git and gix-validate list them.
    let ignorable = |c: &char| {
        matches!(
            *c as u32,
            0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff
        )
    };
    let name: String = name.chars().filter(|c| !ignorable(c)).collect();
    name.to_lowercase().to_uppercase().to_lowercase() == ".gitattributes"
}

/// `path` and each of its parent directories, with whether it is a directory.
fn path_and_parents(path: &BStr) -> impl Iterator<Item = (&BStr, bool)> {
    path.find_iter("/")
        .map(move |end| (path[..end].as_bstr(), true))
        .chain(std::iter::once((path, false)))
}

/// Refuse a checkout that changes what `git-lfs` reads from `.lfsconfig` while it converts the
/// files of the driver `lfs`, which is what git runs it for.
///
/// git writes in the order of the index, so `.lfsconfig` is new before the files after it are
/// converted; gitperoxide converts every file before its first change, so `git-lfs` would read
/// the one before. Another `fetchexclude` writes a pointer as a success, another `lfs.url` asks
/// another server. `git-lfs` reads `.lfsconfig` from the worktree, else from the index, else
/// from `HEAD`: before the checkout, that is the worktree, the index, then `HEAD` (in a clone,
/// the target, which `HEAD` already points to); after it, the target's blob if the checkout
/// writes it, and the index or `HEAD` if it removes it, since git writes them once the files
/// are written. Line endings are not compared, so that `core.autocrlf` changes nothing. A
/// `.lfsconfig` that is kept, local changes and all, is read alike by both.
///
/// Also refused: a symbolic link as `.lfsconfig`, as what it points to is not followed, and a
/// name that differs from `.lfsconfig` in case only in the target, which `git-lfs` reads on a
/// filesystem that ignores case.
fn check_lfs_config(
    repo: &gix::Repository,
    workdir: &Path,
    plan: &Plan,
    [index, head, target]: [&gix::index::State; 3],
    is_clone: bool,
) -> Result<(), Error> {
    const NAME: &str = ".lfsconfig";
    let refuse = |why: &str| {
        Err(Error::Unsupported(format!(
            "{why}, while the 'lfs' filter driver converts files"
        )))
    };
    if target.entries().iter().any(|entry| {
        let path = entry.path(target);
        path != NAME && path.eq_ignore_ascii_case(NAME.as_bytes())
    }) {
        return refuse("a '.lfsconfig' in another case in the target");
    }
    let entry = |state: &gix::index::State| {
        state
            .entry_by_path_and_stage(NAME.into(), gix::index::entry::Stage::Unconflicted)
            .map(|entry| (entry.id, entry.mode))
    };
    let on_disk = std::fs::symlink_metadata(workdir.join(NAME));
    let is_link = on_disk.as_ref().is_ok_and(|metadata| metadata.is_symlink());
    if is_link
        || [index, head, target]
            .iter()
            .any(|state| entry(state).is_some_and(|(_, mode)| mode == EntryMode::SYMLINK))
    {
        return refuse("a symbolic link as '.lfsconfig'");
    }
    let written = plan.writes.iter().any(|write| write.path == NAME);
    let removed = plan.removals.iter().any(|removal| removal.path == NAME);
    if !written && !removed {
        return Ok(());
    }
    let blob = |id: Option<(gix::ObjectId, EntryMode)>| -> Result<Option<Vec<u8>>, Error> {
        id.map(|(id, _)| {
            repo.find_blob(id)
                .map(|blob| blob.data.clone())
                .map_err(Error::boxed(Error::Objects))
        })
        .transpose()
    };
    let recorded =
        |index: &gix::index::State| entry(index).or(entry(if is_clone { target } else { head }));
    let before = match std::fs::read(workdir.join(NAME)) {
        Ok(data) => Some(data),
        Err(err) if is_absent(&err) => blob(recorded(index))?,
        Err(err) => return Err(Error::Worktree(err)),
    };
    let after = if written {
        blob(entry(target))?
    } else {
        blob(recorded(index))?
    };
    let lines = |data: Option<Vec<u8>>| data.map(|data| data.replace(b"\r\n", b"\n"));
    if lines(before) != lines(after) {
        return refuse("a change to '.lfsconfig'");
    }
    Ok(())
}

/// Read the driver `name` into `read`, unless it is there.
pub(crate) fn read_driver(
    repo: &gix::Repository,
    read: &mut HashMap<BString, Driver>,
    name: &BStr,
) -> Result<(), Error> {
    if !read.contains_key(name) {
        read.insert(
            name.to_owned(),
            Driver::read(&repo.config_snapshot(), name)?,
        );
    }
    Ok(())
}

/// What a [`filter::Runner`] is made with, once a driver is to run.
#[derive(Clone, Copy)]
struct Launcher<'a> {
    metadata: &'a filter::Metadata,
    should_interrupt: &'a AtomicBool,
}

impl<'a> Launcher<'a> {
    fn runner<'r>(
        self,
        repo: &gix::Repository,
        runner: &'r mut Option<filter::Runner<'a>>,
    ) -> Result<&'r mut filter::Runner<'a>, Error> {
        if runner.is_none() {
            let launch = filter::Launch::new(repo)?;
            *runner = Some(filter::Runner::new(
                launch,
                self.metadata.clone(),
                self.should_interrupt,
            ));
        }
        Ok(runner.as_mut().expect("just created"))
    }
}

/// The size `len` as the index records it, as git compares it: the lower 32 bits, and for a
/// non-zero multiple of 4 GiB a value that is not zero, which would mark the entry racy.
pub(crate) fn index_size(len: u64) -> u32 {
    match len as u32 {
        0 if len != 0 => 0x8000_0000,
        size => size,
    }
}

/// What [`compare_converted`] looks at.
struct Compared<'a, 'repo> {
    repo: &'repo gix::Repository,
    /// `repo` without drivers.
    quiet: &'a gix::Repository,
    workdir: &'a Path,
    index: &'a gix::index::State,
    head: &'a gix::index::State,
    target: &'a gix::index::State,
    mode: Mode,
    drivers: &'a HashSet<BString>,
    /// Whether drivers may run. Files to which one applies are left as they are otherwise.
    run_drivers: bool,
}

/// Compare files with their blobs once converted as git stores them, where gix-status found them
/// changed or cannot tell: it runs no driver, and takes a file of another size than the index
/// records for changed. A file found the same becomes unchanged, even if its bytes are not those
/// that git writes for its blob, such as one with other line endings: `git status` does not show
/// it, and `git switch` writes over it.
///
/// A file is compared only where the result changes what the checkout does: with [`Mode::Safe`],
/// for a file whose index entry is the same as in `HEAD` and that the target changes or removes;
/// with [`Mode::Force`], for a file marked assume-unchanged that the target has otherwise.
/// `git switch` runs `clean` for every file whose metadata changed, and stops if a required one
/// fails, even for a file it does not write; nothing in git asks for that stop.
///
/// As git does, a file is changed without a comparison if its executable bit or its kind changed.
/// git compares the metadata only of files marked assume-unchanged. Such a file is changed here
/// if no driver applies to it, or if its size is not what the index records (unless that is
/// zero). The drivers and line endings are those of the worktree's `.gitattributes`, as git uses
/// them to compare; the line endings are converted with the index entry's blob, which `text=auto`
/// needs. A driver that is not required and fails leaves the file to be compared as it is. A file
/// that cannot be read stays changed.
fn compare_converted<'a>(
    compared: Compared<'_, '_>,
    status: &mut HashMap<BString, Seen>,
    (runner, launch): (&mut Option<filter::Runner<'a>>, Launcher<'a>),
    read_drivers: &mut HashMap<BString, Driver>,
) -> Result<(), Error> {
    let Compared {
        repo,
        quiet,
        workdir,
        index,
        head,
        target,
        mode,
        drivers,
        run_drivers,
    } = compared;
    let stage0 = |state: &gix::index::State, path: &BStr| {
        state
            .entry_by_path_and_stage(path, gix::index::entry::Stage::Unconflicted)
            .map(|entry| (entry.id, entry.mode))
    };
    let mut candidates: Vec<&BString> = status
        .iter()
        .filter(|(_, seen)| match seen {
            Seen::Modified { mode_changed, .. } => !mode_changed,
            Seen::Fresh(fresh) => !fresh.reproducible,
            _ => false,
        })
        .map(|(path, _)| path)
        .collect();
    candidates.sort();
    let mut converter: Option<Converter<'_>> = None;
    let mut temporary: Option<filter::Temporary> = None;
    let stat_options = quiet.stat_options().map_err(Error::boxed(Error::Status))?;
    let mut unchanged = Vec::new();
    for path in candidates {
        if launch.should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        let path = path.as_bstr();
        let Some(entry) =
            index.entry_by_path_and_stage(path, gix::index::entry::Stage::Unconflicted)
        else {
            continue;
        };
        let in_index = Some((entry.id, entry.mode));
        let in_target = stage0(target, path);
        let assumed = entry.flags.contains(Flags::ASSUME_VALID);
        let matters = in_target != in_index
            && match mode {
                Mode::Safe => stage0(head, path) == in_index,
                Mode::Force => assumed,
            };
        if !matters || entry.mode == EntryMode::SYMLINK || entry.mode.is_submodule() {
            continue;
        }
        let converter = match &mut converter {
            Some(converter) => converter,
            None => converter.insert(Converter::new(
                quiet,
                index,
                gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
            )?),
        };
        // Without the blob, nothing tells that the file is the same.
        let Ok(blob) = repo.find_blob(entry.id) else {
            continue;
        };
        let has_id = || Ok(blob.data.find(b"$Id:").is_some());
        let (refusal, driver) = converter.refusal_and_driver(path, drivers, has_id)?;
        if refusal.is_some() {
            continue;
        }
        let file = worktree_path(workdir, path)?;
        // One that cannot be read is a local change, as with git, whatever converts it.
        let metadata = match std::fs::symlink_metadata(&file) {
            Ok(metadata) if metadata.is_file() && std::fs::File::open(&file).is_ok() => metadata,
            _ => continue,
        };
        let data = if let Some(name) = driver {
            if !run_drivers {
                continue;
            }
            let other_size = entry.stat.size != 0 && entry.stat.size != index_size(metadata.len());
            if assumed && other_size {
                continue;
            }
            read_driver(repo, read_drivers, name.as_bstr())?;
            let temporary = match &mut temporary {
                Some(temporary) => temporary,
                None => temporary.insert(filter::Temporary::create(repo.git_dir())?),
            };
            // One file at a time, removed once read.
            let output = temporary.file(0);
            let cleaned =
                launch
                    .runner(repo, runner)?
                    .clean(&read_drivers[&name], path, &file, &output)?;
            let data = if matches!(cleaned, filter::Cleaned::Converted) {
                std::fs::read(&output).map_err(Error::Worktree)?
            } else {
                std::fs::read(&file).map_err(Error::Worktree)?
            };
            std::fs::remove_file(&output).ok();
            data
        } else {
            if assumed {
                continue;
            }
            let Ok(data) = std::fs::read(&file) else {
                continue;
            };
            data
        };
        let converted = converter.convert_to_git(&data, path, &mut |buf| {
            buf.extend_from_slice(&blob.data);
            Ok(Some(()))
        })?;
        if converted == *blob.data {
            let stat = file_stat(workdir, path, ListedKind::File)?.expect("a file");
            unchanged.push((
                path.to_owned(),
                Fresh {
                    stat,
                    racy: stat.matches(&entry.stat, stat_options),
                    // Unchanged as git compares it, which is all that counts here: the target
                    // has another entry, so the file is not kept.
                    reproducible: true,
                    conclusive: true,
                },
            ));
        }
    }
    for (path, fresh) in unchanged {
        status.insert(path, Seen::Fresh(fresh));
    }
    Ok(())
}

/// What gix-status found for an entry of the index.
enum Seen {
    /// The file is unchanged as gix-status compares it (after converting it as git would to
    /// store it), but its recorded metadata is outdated, or the entry is racy.
    Fresh(Fresh),
    /// The file was changed. With `smudge`, the recorded metadata matches the file, and the
    /// entry is racily clean. With `mode_changed`, its executable bit changed.
    Modified { smudge: bool, mode_changed: bool },
    /// The file is an intent-to-add file.
    IntentToAdd,
    /// gix-status reports the file as removed: it may be missing, or blocked by something else.
    Removed,
    /// A regular file is where the entry has a symbolic link, or the other way round.
    TypeChanged,
    /// The path is unmerged, or the entry is a submodule whose content was looked at, which
    /// [`NoSubmodules`] never asks for.
    Other,
}

/// A file of [`Seen::Fresh`].
struct Fresh {
    /// The metadata of the file.
    stat: Stat,
    /// The metadata matches what the index records, as gix compares it: the entry is racy, which
    /// is why its content was compared.
    racy: bool,
    /// From gix-status: the file has the bytes of the blob, or of the blob converted for the
    /// worktree with the attributes gix-status used, so that the blob can make it again. This is
    /// false for a file that only converts to the blob, such as one whose line endings were
    /// swapped at the same size, and for files to which a filter driver, `working-tree-encoding`
    /// or `ident` for a blob with `$Id:` applies. Symbolic links that `core.symlinks` keeps links
    /// are reproducible.
    ///
    /// [`compare_converted`] sets it for files that convert to their blobs, which it looks at only
    /// where the checkout writes over them or removes them.
    reproducible: bool,
    /// Whether the file was compared as git compares it. It was not if one of the conversions
    /// applies that gitperoxide leaves out here ([`Converter::refusal`]).
    conclusive: bool,
}

/// Compare the index with the worktree. Entries without changes are left out. `repo` must have
/// no commands for filter drivers ([`convert::without_drivers`]), `symlinks` is `core.symlinks` and
/// `drivers` are the names of the drivers of the configuration.
///
/// gix-status skips entries marked assume-unchanged, so it looks at a copy of the index without
/// that mark. In the copy, a `.gitattributes` whose file is gone or a directory has the mode of
/// [`convert::mode_to_read_after_worktree`]; it is found to be removed whatever its mode.
fn worktree_status(
    repo: &gix::Repository,
    index: &gix::index::State,
    symlinks: bool,
    drivers: &HashSet<BString>,
    should_interrupt: &AtomicBool,
) -> Result<HashMap<BString, Seen>, Error> {
    use gix::filter::plumbing::driver::apply::CleanFilterError;
    use gix::status::plumbing::index_as_worktree::{Change, EntryStatus, traits::FastEq};
    use gix::status::plumbing::index_as_worktree_with_renames::{Entry, Recorder};

    let workdir = repo.workdir().ok_or(Error::NoWorktree)?;
    let mut examined = index.clone();
    for (entry, path) in examined.entries_mut_with_paths() {
        entry.flags.remove(Flags::ASSUME_VALID);
        if convert::is_attribute_file(path) {
            let is_removed = match std::fs::symlink_metadata(worktree_path(workdir, path)?) {
                Ok(metadata) => metadata.is_dir(),
                Err(err) if is_absent(&err) => true,
                Err(err) => return Err(Error::Worktree(err)),
            };
            if is_removed {
                entry.mode = convert::mode_to_read_after_worktree(workdir, path, entry.mode)?;
            }
        }
    }
    // gix-status fails on files with a `filter` that no configuration has, which git converts as
    // if it was not there. They are compared again once the names are known.
    let mut named: Option<gix::Repository> = None;
    let recorder = loop {
        let mut recorder = Recorder::default();
        named
            .as_ref()
            .unwrap_or(repo)
            .index_worktree_status(
                &examined,
                std::iter::empty::<&BStr>(),
                &mut recorder,
                FastEq,
                NoSubmodules,
                &mut gix::progress::Discard,
                || should_interrupt.load(Ordering::Relaxed),
                Default::default(),
            )
            .map_err(Error::boxed(Error::Status))?;
        if should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        let known = convert::defined_drivers(&named.as_ref().unwrap_or(repo).config_snapshot());
        let unknown: HashSet<_> = recorder
            .records
            .iter()
            .filter_map(|record| {
                record
                    .as_ref()
                    .err()?
                    .downcast_any_ref::<CleanFilterError>()
            })
            .map(|err| err.name.clone())
            .filter(|name| !known.contains(name))
            .collect();
        if unknown.is_empty() {
            break recorder;
        }
        convert::name_drivers(named.get_or_insert_with(|| repo.clone()), &unknown)?;
    };

    let stat_options = repo.stat_options().map_err(Error::boxed(Error::Status))?;
    let executable_bit = repo
        .filesystem_options()
        .map_err(Error::boxed(Error::Status))?
        .executable_bit;
    // With the attributes gix-status used: the worktree's `.gitattributes` first.
    let mut converter: Option<Converter<'_>> = None;
    let mut seen = HashMap::new();
    for record in recorder.records {
        let record = match record {
            Ok(record) => record,
            Err(err) => match err.relative_path.clone() {
                // git takes a file that it cannot open for changed.
                Some(path) if cannot_be_opened(&worktree_path(workdir, path.as_bstr())?) => {
                    let file = worktree_path(workdir, path.as_bstr())?;
                    let metadata = gix::index::fs::Metadata::from_path_no_follow(&file).ok();
                    let entry = index.entry_by_path(path.as_bstr());
                    let (mut smudge, mut mode_changed) = (false, false);
                    if let (Some(metadata), Some(entry)) = (metadata, entry) {
                        let is_executable = entry.mode == EntryMode::FILE_EXECUTABLE;
                        mode_changed = executable_bit && metadata.is_executable() != is_executable;
                        smudge = !mode_changed
                            && Stat::from_fs(&metadata)
                                .is_ok_and(|stat| stat.matches(&entry.stat, stat_options));
                    }
                    let changed = Seen::Modified {
                        smudge,
                        mode_changed,
                    };
                    seen.insert(path, changed);
                    continue;
                }
                _ => return Err(Error::Status(err.into_error().into())),
            },
        };
        let Entry::Modification {
            entry,
            rela_path,
            status,
            ..
        } = record
        else {
            continue;
        };
        let state = match status {
            EntryStatus::NeedsUpdate(stat) => {
                let racy = stat.matches(&entry.stat, stat_options);
                let file = worktree_path(workdir, rela_path)?;
                let metadata = std::fs::symlink_metadata(&file).map_err(Error::Worktree)?;
                // A symbolic link is compared by its target, also with `core.symlinks=false`.
                let link_as_file = entry.mode == EntryMode::SYMLINK && !symlinks;
                let mut conclusive = true;
                let reproducible = if entry.mode.is_submodule()
                    || (entry.mode == EntryMode::SYMLINK && !link_as_file)
                    || (link_as_file && metadata.is_symlink())
                {
                    true
                } else if !metadata.is_file() {
                    false
                } else {
                    let converter = match &mut converter {
                        Some(converter) => converter,
                        None => converter.insert(Converter::new(
                            repo,
                            index,
                            gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
                        )?),
                    };
                    let blob = repo
                        .find_blob(entry.id)
                        .map_err(Error::boxed(Error::Objects))?;
                    let expected = if link_as_file {
                        Some(blob.data.clone())
                    } else {
                        let has_id = || Ok(blob.data.find(b"$Id:").is_some());
                        match converter.refusal(rela_path, drivers, has_id)? {
                            Some(_) => None,
                            None => Some(converter.convert_to_worktree(&blob.data, rela_path)?.0),
                        }
                    };
                    conclusive = expected.is_some();
                    match expected {
                        None => false,
                        Some(expected) => {
                            let data = std::fs::read(&file).map_err(Error::Worktree)?;
                            data == blob.data || data == expected
                        }
                    }
                };
                Seen::Fresh(Fresh {
                    stat,
                    racy,
                    reproducible,
                    conclusive,
                })
            }
            EntryStatus::Change(Change::Removed) => Seen::Removed,
            EntryStatus::Change(Change::Modification {
                set_entry_stat_size_zero,
                executable_bit_changed,
                ..
            }) => Seen::Modified {
                smudge: set_entry_stat_size_zero,
                mode_changed: executable_bit_changed,
            },
            EntryStatus::IntentToAdd => Seen::IntentToAdd,
            EntryStatus::Change(Change::Type { .. }) => Seen::TypeChanged,
            EntryStatus::Change(Change::SubmoduleModification(_))
            | EntryStatus::Conflict { .. } => Seen::Other,
        };
        seen.insert(rela_path.to_owned(), state);
    }
    if cfg!(windows) {
        for path in paths_below_links(workdir, index)? {
            seen.insert(path.to_owned(), Seen::Removed);
        }
    }
    Ok(seen)
}

/// The paths of `index` with something at a parent that is no directory, but leads to one.
///
/// gix-status looks at the files that a junction leads to, and finds them unchanged if they are the
/// same there. The checkout neither writes nor removes files through one.
fn paths_below_links<'a>(
    workdir: &Path,
    index: &'a gix::index::State,
) -> Result<Vec<&'a BStr>, Error> {
    let mut known: HashMap<&BStr, bool> = HashMap::new();
    let mut below = Vec::new();
    for entry in index.entries() {
        let path = entry.path(index);
        for (parent, _) in path_and_parents(path).filter(|(_, is_dir)| *is_dir) {
            let is_link = match known.get(parent) {
                Some(is_link) => *is_link,
                None => {
                    let metadata = std::fs::symlink_metadata(worktree_path(workdir, parent)?);
                    let is_link = metadata.is_ok_and(|metadata| {
                        metadata.is_symlink() || is_reparse_point(&metadata) && !metadata.is_dir()
                    });
                    known.insert(parent, is_link);
                    is_link
                }
            };
            if is_link {
                if entry.stage_raw() == 0 {
                    below.push(path);
                }
                break;
            }
        }
    }
    Ok(below)
}

/// Whether there is a regular file at `path` that cannot be opened.
fn cannot_be_opened(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
        && std::fs::File::open(path).is_err_and(|err| !is_absent(&err))
}

/// Submodules are never looked into, as git does not look into them without
/// `submodule.recurse`: the directory at a submodule's path counts as unchanged, whatever it
/// holds, without reading it. gix-status asks this for every submodule whose path is a
/// directory, and takes `None` as no change.
#[derive(Clone)]
struct NoSubmodules;

impl gix::status::plumbing::index_as_worktree::traits::SubmoduleStatus for NoSubmodules {
    type Output = ();

    fn status(
        &mut self,
        _entry: &gix::index::Entry,
        _rela_path: &BStr,
    ) -> gix::Result<Option<Self::Output>> {
        Ok(None)
    }
}

/// What `lstat` finds at a path and its parents.
enum Probe {
    /// Nothing is at the path; its parents are directories as far as they exist.
    Missing,
    /// A regular file is at the path, and its parents are directories.
    File,
    /// A symbolic link is at the path, and its parents are directories.
    Symlink,
    /// A directory (not a symbolic link) is at the path, and its parents are directories.
    Directory,
    /// A regular file is at this parent, and the parents above it are directories.
    FileAtParent(BString),
    /// Something else is at the path, a non-directory at a parent, or `lstat` failed.
    Other,
}

/// Look at `path` and its parents with `lstat`, from the top, without following symbolic links.
fn probe(workdir: &Path, path: &BStr) -> Result<Probe, Error> {
    for (name, is_dir) in path_and_parents(path) {
        let metadata = match std::fs::symlink_metadata(worktree_path(workdir, name)?) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Probe::Missing),
            Err(_) => return Ok(Probe::Other),
        };
        if is_dir {
            if metadata.is_file() {
                return Ok(Probe::FileAtParent(name.to_owned()));
            }
            if !metadata.is_dir() {
                return Ok(Probe::Other);
            }
        } else if metadata.is_file() {
            return Ok(Probe::File);
        } else if metadata.is_symlink() {
            return Ok(Probe::Symlink);
        } else if metadata.is_dir() {
            return Ok(Probe::Directory);
        } else {
            return Ok(Probe::Other);
        }
    }
    Ok(Probe::Other)
}

/// What is in the worktree at a path that only the target tree has.
enum NewPath {
    /// The state, and the path of the file or symbolic link in the way, if any.
    State(Worktree, Option<BString>),
    /// A directory (not a symbolic link) is at the path, and its parents are directories.
    Directory,
}

/// The worktree state of a path that only the target tree has, and the path of the file or
/// symbolic link in its way, if any.
///
/// With `ignore_case`, the path may name the file of a removed path that differs only in case:
/// that file is removed before the new one is written. A directory of the new path must exist
/// under the very same name, as git refuses to write into a directory whose name differs in case
/// when something untracked keeps it from being removed.
///
/// A file of the index at a parent is not in the way: its own decision removes it first, or
/// refuses the checkout. A symbolic link of the index there is refused as unsupported, unless
/// Safe already refuses it, as gix would read the new path's attributes through it. A directory
/// at a parent that is a file of `HEAD` or the index, without index entries below it, is refused
/// as unsupported too: git writes into it, keeping the files it does not overwrite.
///
/// A symbolic link at a parent that leads to a directory is refused with [`Mode::Force`], which
/// would replace it by a directory: the attributes of the new path are determined before that,
/// when gix reads them through the link, where git reads them once the link is gone. Off Unix,
/// symbolic links at the path or a parent are refused, as Windows removes links to directories
/// in another way than files.
#[allow(clippy::too_many_arguments)]
fn classify_new_path(
    workdir: &Path,
    path: &BStr,
    mode: Mode,
    paths: &Paths<'_>,
    decisions: &Decisions<'_>,
    removed_by_key: &HashMap<BString, &BStr>,
    checked_dirs: &mut HashSet<BString>,
    (ignore_case, precompose_unicode): (bool, bool),
) -> Result<NewPath, Error> {
    for (name, is_dir) in path_and_parents(path) {
        if is_dir && checked_dirs.contains(name) {
            continue;
        }
        let metadata = match std::fs::symlink_metadata(worktree_path(workdir, name)?) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(NewPath::State(Worktree::Missing, None));
            }
            Err(err) => return Err(Error::Worktree(err)),
        };
        if metadata.is_symlink() && !cfg!(unix) {
            return Err(Error::Unsupported(format!(
                "the symbolic link '{name}' in the way of '{path}' on this platform"
            )));
        }
        if is_dir {
            if !metadata.is_dir() {
                if paths.is_staged(name) {
                    let refused = matches!(decisions.get(name), Some((Decision::Refuse(_), _)));
                    // A file at the path of a submodule that the checkout removes is refused
                    // by `check_removed_gitlinks`; at one that it keeps, with Safe, by
                    // `refuse_files_over_kept_paths`.
                    if metadata.is_file() || (mode == Mode::Safe && refused) {
                        return Ok(NewPath::State(Worktree::Missing, None));
                    }
                    return Err(Error::Unsupported(format!(
                        "'{name}' of the index, in the way of '{path}', is not a regular file in \
                         the worktree"
                    )));
                }
                let link_to_dir = metadata.is_symlink()
                    && std::fs::metadata(worktree_path(workdir, name)?)
                        .is_ok_and(|metadata| metadata.is_dir());
                if mode == Mode::Force && link_to_dir {
                    return Err(Error::Unsupported(format!(
                        "the symbolic link '{name}' to a directory, in the way of '{path}'"
                    )));
                }
                return Ok(NewPath::State(Worktree::Untracked, Some(name.to_owned())));
            }
            let tracked_file = paths.head.contains_key(name) || paths.index.contains_key(name);
            // A submodule that the checkout removes is checked for itself.
            let removed_gitlink = matches!(decisions.get(name), Some((Decision::Remove, _)))
                && paths
                    .index
                    .get(name)
                    .copied()
                    .flatten()
                    .is_some_and(|entry| entry.mode == EntryMode::COMMIT);
            if tracked_file && !paths.index_has_paths_below(name) && !removed_gitlink {
                let gitlink = is_gitlink(paths.head.get(name).copied())
                    || paths
                        .index
                        .get(name)
                        .copied()
                        .flatten()
                        .is_some_and(|entry| entry.mode == EntryMode::COMMIT);
                return Err(Error::Unsupported(if gitlink {
                    format!(
                        "the submodule '{name}' of HEAD or the index, whose directory the \
                         target tree writes '{path}' into"
                    )
                } else {
                    format!(
                        "'{name}' is a file of HEAD or the index and a directory in the \
                         worktree, where the target tree adds '{path}'"
                    )
                }));
            }
            if ignore_case && !has_exact_name(workdir, name, precompose_unicode)? {
                return Err(Error::Unsupported(format!(
                    "the directory '{name}' of '{path}' exists in the worktree in another case"
                )));
            }
            checked_dirs.insert(name.to_owned());
            continue;
        }
        if metadata.is_dir() {
            return Ok(NewPath::Directory);
        }
        let renamed = removed_by_key
            .get(&fs_key(name, true, false))
            .map(|removed| same_file(workdir, name, removed, &metadata, precompose_unicode))
            .transpose()?
            .unwrap_or(false);
        if renamed {
            return Ok(NewPath::State(Worktree::Missing, None));
        }
        return Ok(NewPath::State(Worktree::Untracked, Some(name.to_owned())));
    }
    Ok(NewPath::State(Worktree::Missing, None))
}

/// Whether the parent directory of `name` has an entry of exactly that name, rather than one that
/// a filesystem ignoring case finds for it.
fn has_exact_name(workdir: &Path, name: &BStr, precompose_unicode: bool) -> Result<bool, Error> {
    let (parent, file_name) = split_parent(name);
    let wanted = fs_key(file_name, false, precompose_unicode);
    Ok(entry_names(workdir, parent)?
        .iter()
        .any(|entry_name| fs_key(entry_name.as_bstr(), false, precompose_unicode) == wanted))
}

/// The parent directory of `name` and its last component.
fn split_parent(name: &BStr) -> (&BStr, &BStr) {
    match name.rfind_byte(b'/') {
        Some(end) => (name[..end].as_bstr(), name[end + 1..].as_bstr()),
        None => ("".into(), name),
    }
}

/// The names of the entries of the directory `dir` of the worktree. A name that is not valid
/// Unicode on Windows is left empty, so that it matches nothing.
fn entry_names(workdir: &Path, dir: &BStr) -> Result<Vec<BString>, Error> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(worktree_path(workdir, dir)?).map_err(Error::Worktree)? {
        let entry = entry.map_err(Error::Worktree)?;
        names.push(
            gix::path::os_str_into_bstr(&entry.file_name())
                .map(ToOwned::to_owned)
                .unwrap_or_default(),
        );
    }
    Ok(names)
}

/// Whether `metadata`, found at the new path `name`, is of the same regular file as the one at
/// the removed path `removed`, whose name differs only in case.
fn same_file(
    workdir: &Path,
    name: &BStr,
    removed: &BStr,
    metadata: &std::fs::Metadata,
    precompose_unicode: bool,
) -> Result<bool, Error> {
    let other = match std::fs::symlink_metadata(worktree_path(workdir, removed)?) {
        Ok(other) => other,
        Err(err) if is_absent(&err) => return Ok(false),
        Err(err) => return Err(Error::Worktree(err)),
    };
    if !metadata.is_file() || !other.is_file() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = (name, precompose_unicode);
        Ok(metadata.dev() == other.dev() && metadata.ino() == other.ino())
    }
    // The standard library offers no file identity here, so the directory listing decides.
    #[cfg(not(unix))]
    {
        let (parent, file_name) = split_parent(name);
        let (removed_parent, removed_file_name) = split_parent(removed);
        if parent != removed_parent {
            return Ok(false);
        }
        Ok(only_entry_is(
            &entry_names(workdir, parent)?,
            file_name,
            removed_file_name,
            precompose_unicode,
        ))
    }
}

/// Whether, of the directory entries `entries`, exactly one may be what the filesystem finds
/// for `name` when it ignores case, and that entry is `removed`.
///
/// An entry may be found for `name` when the two are equal under Unicode's lowercase or its
/// uppercase mapping. The filesystem's folding may differ from both (NTFS compares uppercase
/// with its own table): taking more names as possibly the same makes the entries count more
/// than one, and the file is taken as another one, which refuses rather than overwrites. A
/// directory that distinguishes case lists `name` itself as well, with the same result.
#[cfg(any(not(unix), test))]
fn only_entry_is(
    entries: &[BString],
    name: &BStr,
    removed: &BStr,
    precompose_unicode: bool,
) -> bool {
    let key = fs_key(name, true, precompose_unicode);
    let upper = upper_key(name, precompose_unicode);
    let mut matching = entries.iter().filter(|entry| {
        fs_key(entry.as_bstr(), true, precompose_unicode) == key
            || upper_key(entry.as_bstr(), precompose_unicode) == upper
    });
    matches!((matching.next(), matching.next()), (Some(only), None) if only.as_bstr() == removed)
}

/// `name` under Unicode's uppercase mapping, after precomposing it if `precompose_unicode`.
#[cfg(any(not(unix), test))]
fn upper_key(name: &BStr, precompose_unicode: bool) -> BString {
    let name = fs_key(name, false, precompose_unicode);
    match name.to_str() {
        Ok(text) => text.to_uppercase().into(),
        Err(_) => name.to_ascii_uppercase().into(),
    }
}

/// What [`check_conversions`] found.
struct Conversions<'repo> {
    /// The converter that writes the files.
    converter: Converter<'repo>,
    /// Where drivers run, the files to write that a driver converts, with its name.
    filtered: HashMap<BString, BString>,
    /// Where drivers run, touched files ([`Plan::touched`]) that a driver converts, to write
    /// again as git does.
    rewritten: Vec<Touched>,
}

/// Refuse files to convert, `checked`, where a filesystem may give another content for a
/// `.gitattributes` that applies to them, because of the names among `paths`.
fn check_attribute_names<'a, I: Iterator<Item = &'a BStr>>(
    paths: impl Fn() -> I,
    checked: &[&BStr],
) -> Result<(), Error> {
    // A filesystem that ignores case reads a tracked `.GITATTRIBUTES` as `.gitattributes`, so
    // the worktree may give its content before the checkout; such names are refused, whatever
    // `core.ignoreCase` says.
    let file_name = |path: &BStr| split_parent(path).1.to_owned();
    if !checked.is_empty() {
        if let Some(path) = paths().find(|path| {
            let name = file_name(path);
            name != b".gitattributes".as_slice() && may_be_gitattributes(name.as_bstr())
        }) {
            return Err(Error::Unsupported(format!(
                "'{path}', which a filesystem may store as .gitattributes"
            )));
        }
        // For the same reason, a written file must not be in a directory that a filesystem may
        // store as one that holds a tracked `.gitattributes` under another name, whatever
        // `core.ignoreCase` and `core.precomposeUnicode` say. Names with characters other than
        // ASCII are assumed to match, as filesystems fold their case and composition in
        // different ways.
        let attribute_dirs: Vec<&BStr> = paths()
            .filter(|path| file_name(path) == b".gitattributes".as_slice())
            .map(attributes_dir)
            .collect();
        for path in checked {
            let dirs = path_and_parents(path)
                .filter(|(_, is_dir)| *is_dir)
                .map(|(dir, _)| dir);
            for dir in dirs {
                if let Some(attribute_dir) = attribute_dirs.iter().find(|attribute_dir| {
                    **attribute_dir != dir && may_be_same_dir(attribute_dir, dir)
                }) {
                    return Err(Error::Unsupported(format!(
                        "'{path}' is in a directory that a filesystem may store as \
                         '{attribute_dir}', which has a .gitattributes file"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Refuse the files `written` that gitperoxide does not convert as git does, and `links`, which are
/// written as files, if a conversion applies to them. Return the files that a driver converts.
fn check_converted(
    repo: &gix::Repository,
    converter: &mut Converter<'_>,
    written: &[&Write],
    links: &[(&BStr, gix::ObjectId)],
    drivers: &HashSet<BString>,
    run_drivers: bool,
) -> Result<HashMap<BString, BString>, Error> {
    let find_blob = |id: gix::ObjectId| repo.find_blob(id).map_err(Error::boxed(Error::Objects));
    let mut filtered = HashMap::new();
    for write in written {
        let path = write.path.as_bstr();
        // The blob is read here only to find `$Id:` in what `ident` applies to.
        let has_id = || Ok(find_blob(write.id)?.data.find(b"$Id:").is_some());
        let (refusal, driver) = if run_drivers {
            converter.refusal_and_driver(path, drivers, has_id)?
        } else {
            (converter.refusal(path, drivers, has_id)?, None)
        };
        if let Some(refusal) = refusal {
            return Err(Error::Unsupported(refusal.describe(path)));
        }
        if let Some(driver) = driver {
            filtered.insert(path.to_owned(), driver);
        }
    }
    for (path, id) in links {
        let converted = converter.has_conversion_attributes(path)?
            || converter
                .convert_to_worktree(&find_blob(*id)?.data, path)?
                .1;
        if converted {
            return Err(Error::Unsupported(format!(
                "the symbolic link '{path}' with core.symlinks=false, which would be converted \
                 when compared with the index"
            )));
        }
    }
    Ok(filtered)
}

/// Check how the files of the checkout are converted, and return the converter that writes them.
///
/// Attributes come from the index after the checkout, as git reads them from the index it checks
/// out, and from `.gitattributes` files in the worktree where that index has none, as git also
/// reads those. `repo` must have no filter drivers ([`convert::without_drivers`]), and `drivers`
/// are the names of the drivers of its configuration. Refused before anything is changed:
///
/// - a regular or executable file to write to which a defined filter driver, unless
///   `run_drivers`, `working-tree-encoding`, or `ident` with a value or for a blob with `$Id:` in
///   it applies: gitperoxide does not convert these as git does.
/// - a `.gitattributes` that the checkout removes from the worktree, where a file is written in
///   its directory or below: git removes it before writing, gix would still read it.
/// - a path of the index after the checkout, or a file to remove, whose name a filesystem may
///   store as `.gitattributes`, and a written file in a directory that a filesystem may store as
///   one with a `.gitattributes` under another name.
/// - without `symlinks` (`core.symlinks`), a symbolic link of the index after the checkout to
///   which a conversion applies: git writes it as a regular file without conversion, but
///   compares it after converting it, as gix-status does.
/// - with Force, a touched file ([`Plan::touched`]) whose bytes differ from what git writes
///   again, or to which one of the conversions above applies. With `run_drivers`, one that a
///   driver converts is written again instead.
fn check_conversions<'repo>(
    repo: &'repo gix::Repository,
    workdir: &Path,
    plan: &Plan,
    symlinks: bool,
    drivers: &HashSet<BString>,
    run_drivers: bool,
) -> Result<Conversions<'repo>, Error> {
    use gix::worktree::stack::state::attributes::Source;

    let result = &plan.result;
    let written: Vec<&Write> = plan
        .writes
        .iter()
        .filter(|write| write.mode != EntryMode::SYMLINK && write.mode != EntryMode::COMMIT)
        .collect();
    let links: Vec<(&BStr, gix::ObjectId)> = if symlinks {
        Vec::new()
    } else {
        result
            .entries()
            .iter()
            .filter(|entry| entry.mode == EntryMode::SYMLINK)
            .map(|entry| (entry.path(result), entry.id))
            .collect()
    };
    // The files whose attributes matter.
    let checked: Vec<&BStr> = written
        .iter()
        .map(|write| write.path.as_bstr())
        .chain(links.iter().map(|(path, _)| *path))
        .chain(plan.touched.iter().map(|touched| touched.path.as_bstr()))
        .collect();
    check_attribute_names(
        || entry_paths(result).chain(plan.removals.iter().map(|removal| removal.path.as_bstr())),
        &checked,
    )?;
    let file_name = |path: &BStr| split_parent(path).1.to_owned();
    // A `.gitattributes` removed from the worktree applies to the files below its directory
    // until it is gone.
    for removal in &plan.removals {
        if file_name(removal.path.as_bstr()) != b".gitattributes".as_slice() {
            continue;
        }
        let dir = attributes_dir(removal.path.as_bstr());
        if let Some(path) = checked.iter().find(|path| is_below(path, dir)) {
            return Err(Error::Unsupported(format!(
                "removing '{}' while writing '{path}', to which it applies until it is removed",
                removal.path
            )));
        }
    }

    let mut converter = Converter::new(repo, result, Source::IdMappingThenWorktree)?;
    let find_blob = |id: gix::ObjectId| repo.find_blob(id).map_err(Error::boxed(Error::Objects));
    let mut filtered =
        check_converted(repo, &mut converter, &written, &links, drivers, run_drivers)?;
    let mut rewritten = Vec::new();
    for Touched { path, id, mode } in &plan.touched {
        let path = path.as_bstr();
        let blob = find_blob(*id)?;
        let expected = if *mode == EntryMode::SYMLINK {
            if symlinks {
                continue;
            }
            blob.data.clone()
        } else {
            let has_id = || Ok(blob.data.find(b"$Id:").is_some());
            let (refusal, driver) = if run_drivers {
                converter.refusal_and_driver(path, drivers, has_id)?
            } else {
                (converter.refusal(path, drivers, has_id)?, None)
            };
            if let Some(refusal) = refusal {
                return Err(Error::Unsupported(format!(
                    "{}, which is unchanged but was touched, so that git writes it again",
                    refusal.describe(path)
                )));
            }
            if let Some(driver) = driver {
                filtered.insert(path.to_owned(), driver);
                rewritten.push(Touched {
                    path: path.to_owned(),
                    id: *id,
                    mode: *mode,
                });
                continue;
            }
            converter.convert_to_worktree(&blob.data, path)?.0
        };
        let file = worktree_path(workdir, path)?;
        // A symbolic link was compared by its target, and is left as it is.
        if std::fs::symlink_metadata(&file)
            .map_err(Error::Worktree)?
            .is_symlink()
        {
            continue;
        }
        let data = std::fs::read(&file).map_err(Error::Worktree)?;
        if data != expected {
            return Err(Error::Unsupported(unsupported_reason(
                path,
                decision::Unsupported::TouchedAndConvertedOtherwise,
            )));
        }
    }
    Ok(Conversions {
        converter,
        filtered,
        rewritten,
    })
}

/// Refuse to change the global attribute file, the file that `info/attributes` leads to, or a
/// symbolic link that leads to one of them, where files are converted: `is_global` tells whether a
/// path is one of these. git reads the file when it writes the first regular file, after removing
/// files, so that whether the old file, the new one or none applies depends on the order of the
/// paths. Only a regular file where nothing is may be added: git has found none by then, and
/// applies none.
fn check_global_attributes_kept(
    plan: &Plan,
    workdir: &Path,
    symlinks: bool,
    is_global: &dyn Fn(&BStr) -> bool,
) -> Result<(), Error> {
    let is_regular = |mode: EntryMode| mode != EntryMode::SYMLINK && mode != EntryMode::COMMIT;
    let converts = !plan.touched.is_empty()
        || plan.writes.iter().any(|write| is_regular(write.mode))
        // Without symbolic links, those of the index are looked up as files.
        || (!symlinks
            && plan
                .result
                .entries()
                .iter()
                .any(|entry| entry.mode == EntryMode::SYMLINK));
    if !converts {
        return Ok(());
    }
    let mut changed = plan
        .removals
        .iter()
        .map(|removal| &removal.path)
        .chain(plan.writes.iter().filter_map(|write| write.clear.as_ref()))
        .chain(plan.touched.iter().map(|touched| &touched.path))
        .chain(plan.replacements.iter().flat_map(|listing| {
            std::iter::once(&listing.path).chain(listing.items.iter().map(|item| &item.path))
        }))
        .find(|path| is_global(path.as_bstr()));
    if changed.is_none() {
        for write in &plan.writes {
            if !is_global(write.path.as_bstr()) {
                continue;
            }
            let file = worktree_path(workdir, write.path.as_bstr())?;
            let added = match std::fs::symlink_metadata(file) {
                Ok(_) => false,
                Err(err) if is_absent(&err) => true,
                Err(err) => return Err(Error::Worktree(err)),
            };
            if !added || !is_regular(write.mode) {
                changed = Some(&write.path);
                break;
            }
        }
    }
    match changed {
        Some(path) => Err(Error::Unsupported(format!(
            "changing '{path}', which leads to the global attribute file or to info/attributes, \
             while converting files"
        ))),
        None => Ok(()),
    }
}

/// The directory of the `.gitattributes` at `path`, without a trailing `/`.
fn attributes_dir(path: &BStr) -> &BStr {
    let dir = &path[..path.len() - b".gitattributes".len()];
    dir.strip_suffix(b"/").unwrap_or(dir).as_bstr()
}

/// Whether `path` is below the directory `dir` (the root if empty).
fn is_below(path: &BStr, dir: &BStr) -> bool {
    dir.is_empty() || (path.starts_with(dir) && path.get(dir.len()) == Some(&b'/'))
}

/// Remove the files of removed paths, and the directories of removed submodules if they are
/// empty, then the directories that became empty.
///
/// Failures are recorded in `outcome` and do not stop the checkout. Directories that cannot be
/// removed, because something remains in them or for another reason, are left. So is a
/// submodule's directory with anything in it, and a file or symbolic link at a submodule's path,
/// as git leaves them. A directory is not removed if it, or one of its parents, is a link
/// (a symbolic link, or a junction on Windows); see [`remove_empty_directory`].
fn remove_files(
    workdir: &Path,
    plan: &Plan,
    outcome: &mut Outcome,
    progress: &mut impl gix::Count,
) {
    let mut dirs = BTreeSet::new();
    for Removal { path, gitlink } in &plan.removals {
        let result = if *gitlink {
            remove_gitlink(workdir, path.as_bstr())
        } else {
            remove_file(workdir, path.as_bstr())
        };
        match result {
            Ok(()) => outcome.files_removed += 1,
            Err(err) if *gitlink && err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) if !*gitlink && is_absent(&err) => {}
            Err(error) => outcome.not_removed.push(PathError {
                path: path.clone(),
                error,
            }),
        }
        progress.inc();
        for (name, is_dir) in path_and_parents(path.as_bstr()) {
            if is_dir {
                dirs.insert((name.find_iter("/").count(), name.to_owned()));
            }
        }
    }
    // Deepest directories first, so that a parent becomes empty before it is removed.
    for (_, dir) in dirs.iter().rev() {
        remove_empty_directory(workdir, dir.as_bstr()).ok();
    }
}

/// Remove the directory of the submodule `path` if it is empty, as git does, without looking into
/// it: `rmdir` fails on a directory with anything in it, and on a file or symbolic link, which
/// it does not follow. [`remove_empty_directory`] says how.
fn remove_gitlink(workdir: &Path, path: &BStr) -> std::io::Result<()> {
    remove_empty_directory(workdir, path)
}

/// Remove the directory `path` if it is empty, as `rmdir` does on Unix.
///
/// Each level is checked again with `lstat` from the root right before, as git checks the parents
/// of what it removes. If a parent is no longer a directory, nothing is removed, since the
/// directory found through it may be outside the worktree; a parent that is gone leaves nothing
/// to remove (`NotFound`). Only a directory itself is removed: a symbolic link, a junction or
/// another reparse point at `path` is left with a "not a directory" error. On Windows,
/// `std::fs::remove_dir` removes a link to a directory, where `rmdir` on Unix fails on it. Git
/// for Windows refuses a symbolic link there; it treats a junction as a directory and removes it
/// when empty, so leaving a junction removes less than git.
pub(crate) fn remove_empty_directory(workdir: &Path, path: &BStr) -> std::io::Result<()> {
    let invalid = |_| std::io::Error::other("path is not valid on this platform");
    for (name, is_parent) in path_and_parents(path) {
        let metadata =
            match std::fs::symlink_metadata(worktree_path(workdir, name).map_err(invalid)?) {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(err),
                Err(err) if !is_parent => return Err(err),
                Err(_) => return Err(changed_since_checked(name)),
            };
        if listed_kind(&metadata) != ListedKind::Directory {
            return Err(if is_parent {
                changed_since_checked(name)
            } else {
                std::io::Error::from(std::io::ErrorKind::NotADirectory)
            });
        }
    }
    std::fs::remove_dir(worktree_path(workdir, path).map_err(invalid)?)
}

/// Remove the file, symbolic link or other non-directory at `path`.
///
/// The parents are checked again with `lstat` from the root right before, as git checks them
/// before it unlinks: if one of them is gone or no longer a real directory (a symbolic link, or
/// a junction or another reparse point on Windows), nothing is removed and the path counts as
/// absent (`NotADirectory`), as git leaves it without a warning. The file found through such a
/// parent may be outside the worktree.
pub(crate) fn remove_file(workdir: &Path, path: &BStr) -> std::io::Result<()> {
    let invalid = |_| std::io::Error::other("path is not valid on this platform");
    for (name, _) in path_and_parents(path).filter(|(_, is_dir)| *is_dir) {
        match std::fs::symlink_metadata(worktree_path(workdir, name).map_err(invalid)?) {
            Ok(metadata) if listed_kind(&metadata) == ListedKind::Directory => {}
            Ok(_) => return Err(std::io::Error::from(std::io::ErrorKind::NotADirectory)),
            Err(err) => return Err(err),
        }
    }
    std::fs::remove_file(worktree_path(workdir, path).map_err(invalid)?)
}

fn changed_since_checked(name: &BStr) -> std::io::Error {
    std::io::Error::other(format!("'{name}' changed since the worktree was checked"))
}

/// How files are written.
#[derive(Clone, Copy)]
struct Writing {
    /// `core.symlinks`: whether symbolic links are created, rather than files with their target.
    symlinks: bool,
    /// Whether what is at the path, or in the way of its parents, is removed. Otherwise it stays,
    /// and the file is not written.
    replace: bool,
}

/// Write the new and modified files, and return the metadata of the files written, and the
/// files that could not be written.
fn write_files(
    repo: &gix::Repository,
    converter: &mut Converter<'_>,
    converted: Option<&HashMap<BString, PathBuf>>,
    workdir: &Path,
    plan: &Plan,
    how: Writing,
    progress: &mut impl gix::Count,
) -> (HashMap<BString, Stat>, Vec<PathError>) {
    let mut written = HashMap::new();
    let mut failed = Vec::new();
    for write in &plan.writes {
        let result = if write.mode == EntryMode::COMMIT {
            write_gitlink(workdir, write, how)
        } else if let Some(file) = converted.and_then(|converted| converted.get(&write.path)) {
            // What the driver wrote, copied into a new file as any other, then dropped to keep
            // the disk space small.
            let result = std::fs::File::open(file)
                .and_then(|mut file| write_file(workdir, write, Content::File(&mut file), how));
            std::fs::remove_file(file).ok();
            result.map(Some)
        } else {
            repo.find_blob(write.id)
                .map_err(std::io::Error::other)
                .and_then(|blob| {
                    if write.mode == EntryMode::SYMLINK {
                        return write_file(workdir, write, Content::Bytes(&blob.data), how);
                    }
                    let (data, _) = converter
                        .convert_to_worktree(&blob.data, write.path.as_bstr())
                        .map_err(std::io::Error::other)?;
                    write_file(workdir, write, Content::Bytes(&data), how)
                })
                .map(Some)
        };
        match result {
            Ok(Some(stat)) => {
                written.insert(write.path.clone(), stat);
            }
            Ok(None) => {}
            Err(error) => failed.push(PathError {
                path: write.path.clone(),
                error,
            }),
        }
        progress.inc();
    }
    (written, failed)
}

/// What a file is written with.
enum Content<'a> {
    Bytes(&'a [u8]),
    /// The output of a filter driver.
    File(&'a mut std::fs::File),
}

/// Write `data` as the file of `write`: a regular file, created with the permissions git gives
/// it (`0777` for an executable file, `0666` otherwise, both reduced by the umask), or, for a
/// symbolic link with [`Writing::symlinks`], a link to `data`. Without it, a
/// symbolic link is written as a regular file with `data`, as git does. `data` is what to write:
/// the blob of a regular or executable file converted for the worktree, and the blob of a
/// symbolic link as it is.
///
/// Like git, whatever is at the path is removed first (with [`Writing::replace`]), and the file is
/// created anew rather than changed in place, also when only the mode changes: other hard links to
/// the file keep their content and permissions. Return the metadata of the file, not following a
/// link.
fn write_file(
    workdir: &Path,
    write: &Write,
    data: Content<'_>,
    how: Writing,
) -> std::io::Result<Stat> {
    use std::io::Write as _;

    let file_path = prepare_write(workdir, write, how)?;
    if how.replace {
        remove_if_present(&file_path)?;
    }
    if let (Content::Bytes(data), true) = (&data, write.mode == EntryMode::SYMLINK && how.symlinks)
    {
        create_symlink(data, &file_path)?;
    } else {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(if write.mode == EntryMode::FILE_EXECUTABLE {
                0o777
            } else {
                0o666
            });
        }
        let mut file = options.open(&file_path)?;
        match data {
            Content::Bytes(data) => file.write_all(data)?,
            Content::File(source) => {
                std::io::copy(source, &mut file)?;
            }
        }
    }
    let metadata = gix::index::fs::Metadata::from_path_no_follow(&file_path)?;
    Stat::from_fs(&metadata).map_err(std::io::Error::other)
}

/// Remove the file or symbolic link in the way of a parent of `write`, if any, create the missing
/// parent directories, and return the path to write to.
fn prepare_write(workdir: &Path, write: &Write, how: Writing) -> std::io::Result<PathBuf> {
    let invalid = |_| std::io::Error::other("path is not valid on this platform");
    let file_path = worktree_path(workdir, write.path.as_bstr()).map_err(invalid)?;
    // A file or symbolic link in the way is removed itself; symbolic links are not followed.
    // Several new paths may share it, so it may already have been replaced by the directory.
    if let Some(clear) = write.clear.as_ref().filter(|_| how.replace) {
        let clear = worktree_path(workdir, clear.as_bstr()).map_err(invalid)?;
        if !std::fs::symlink_metadata(&clear).is_ok_and(|metadata| metadata.is_dir()) {
            remove_if_present(&clear)?;
        }
    }
    create_parents(workdir, write.path.as_bstr())?;
    Ok(file_path)
}

/// Write the submodule (gitlink) of `write` as git does: create its directory if there is none,
/// with the permissions `0777` reduced by the umask, after removing a file or symbolic link at
/// its path. A directory that is there is left as it is, whatever it holds; nothing in it is
/// read. Return the metadata of the directory if it was created.
fn write_gitlink(workdir: &Path, write: &Write, how: Writing) -> std::io::Result<Option<Stat>> {
    let dir_path = prepare_write(workdir, write, how)?;
    match std::fs::symlink_metadata(&dir_path) {
        Ok(metadata) if metadata.is_dir() => return Ok(None),
        Ok(_) if how.replace => std::fs::remove_file(&dir_path)?,
        Ok(_) => return Err(std::io::ErrorKind::AlreadyExists.into()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    std::fs::create_dir(&dir_path)?;
    let metadata = gix::index::fs::Metadata::from_path_no_follow(&dir_path)?;
    Stat::from_fs(&metadata)
        .map(Some)
        .map_err(std::io::Error::other)
}

/// Create the missing parent directories of `path`, one at a time from the top, and fail if one
/// of them is something other than a directory. Symbolic links are not followed, so that nothing
/// is written outside the worktree even if the worktree changed since it was checked, as git
/// checks when it writes.
fn create_parents(workdir: &Path, path: &BStr) -> std::io::Result<()> {
    for (dir, _) in path_and_parents(path).filter(|(_, is_dir)| *is_dir) {
        let dir_path = worktree_path(workdir, dir)
            .map_err(|_| std::io::Error::other("path is not valid on this platform"))?;
        match std::fs::symlink_metadata(&dir_path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    format!("'{dir}' is not a directory"),
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&dir_path)?;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn create_symlink(target: &[u8], link: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), link)
}

/// Symbolic links are refused before anything is written on this platform.
#[cfg(not(unix))]
fn create_symlink(_target: &[u8], _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "gitperoxide does not create symbolic links on this platform",
    ))
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if !is_absent(&err) => Err(err),
        _ => Ok(()),
    }
}

/// Write `result` as the new index into `lock`, and give it the modification time `modified`, if
/// there is one.
pub(crate) fn write_index(
    repo: &gix::Repository,
    lock: gix::lock::File,
    result: gix::index::State,
    modified: Option<std::time::SystemTime>,
) -> Result<(), Error> {
    use std::io::Write;

    let config = repo.config_snapshot();
    let skip_hash = config
        .boolean("index.skipHash")
        .or_else(|| config.boolean("feature.manyFiles"))
        .unwrap_or(false);
    let file = gix::index::File::from_state(result, repo.index_path());
    let mut out = std::io::BufWriter::new(lock);
    file.write_to(
        &mut out,
        gix::index::write::Options {
            extensions: gix::index::write::Extensions::None,
            skip_hash,
        },
    )
    .map_err(Error::boxed(Error::Index))?;
    out.flush().map_err(Error::boxed(Error::Index))?;
    let mut lock = out
        .into_inner()
        .map_err(|err| Error::Index(err.into_error().into()))?;
    if let Some(modified) = modified {
        lock.with_mut(|file| file.set_modified(modified))
            .map_err(Error::boxed(Error::Index))?;
    }
    lock.commit()
        .map_err(|err| Error::Index(err.error.into()))?;
    Ok(())
}

/// The content of a directory in the way of a file to write, as found while checking: every
/// entry below it, depth-first in the order `read_dir` returns them, a directory before its
/// content. This is the order in which git's `remove_subtree` removes them.
struct Listing {
    /// The directory, relative to the worktree root.
    path: BString,
    items: Vec<Listed>,
}

/// An entry of a [`Listing`].
struct Listed {
    /// The path relative to the worktree root.
    path: BString,
    kind: ListedKind,
    /// The metadata of a file or symbolic link, to find out whether it changed since.
    stat: Option<Stat>,
}

/// What `lstat` found for a [`Listed`] entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListedKind {
    Directory,
    File,
    /// A symbolic link, which is never followed.
    Symlink,
    /// On Windows, a reparse point that is not a symbolic link or junction, such as a
    /// placeholder of a file synchronization service. The standard library takes it for a
    /// directory or a file.
    ReparsePoint,
    /// Something else, such as a FIFO, a socket or a device.
    Other,
}

fn listed_kind(metadata: &std::fs::Metadata) -> ListedKind {
    if metadata.is_symlink() {
        ListedKind::Symlink
    } else if is_reparse_point(metadata) {
        ListedKind::ReparsePoint
    } else if metadata.is_dir() {
        ListedKind::Directory
    } else if metadata.is_file() {
        ListedKind::File
    } else {
        ListedKind::Other
    }
}

#[cfg(windows)]
pub(crate) fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
pub(crate) fn is_reparse_point(_metadata: &std::fs::Metadata) -> bool {
    false
}

/// The metadata of what is at `path` if it is a file or a symbolic link of `kind`.
fn file_stat(workdir: &Path, path: &BStr, kind: ListedKind) -> Result<Option<Stat>, Error> {
    if !matches!(kind, ListedKind::File | ListedKind::Symlink) {
        return Ok(None);
    }
    let metadata = gix::index::fs::Metadata::from_path_no_follow(&worktree_path(workdir, path)?)
        .map_err(Error::Worktree)?;
    Ok(Some(Stat::from_fs(&metadata).map_err(|err| {
        Error::Worktree(std::io::Error::other(err))
    })?))
}

/// What `lstat` found at the paths the checkout may change, and their parents, before the
/// worktree was compared with the index. Once filter drivers ran, which takes as long as their
/// downloads, the paths that the checkout changes are compared with it again
/// ([`Recorded::check`]): a file saved meanwhile, by the user or by a driver, must not be
/// overwritten or removed on the strength of what was decided before.
///
/// The checkout changes only paths whose entries differ between `HEAD`, the index and the target
/// tree ([`Recorded::take`]), and paths that gix-status reports ([`Recorded::add`]), which are
/// added right after it: the paths that are the same everywhere and unchanged are left out, as
/// they are most of a large tree.
struct Recorded(HashMap<BString, Recording>);

/// What [`Recorded`] holds for a path.
#[derive(Debug, PartialEq, Eq)]
enum Recording {
    Absent,
    /// Only its kind counts: what is in it is compared where the checkout replaces it.
    Directory,
    /// A file, symbolic link, or anything else, with its kind and metadata.
    Other(ListedKind, Option<Stat>),
}

impl Recorded {
    fn take(workdir: &Path, states: [&gix::index::State; 3]) -> Result<Recorded, Error> {
        type Entries = [Option<(gix::ObjectId, EntryMode)>; 3];
        let mut entries: BTreeMap<&BStr, Entries> = BTreeMap::new();
        for (index, state) in states.into_iter().enumerate() {
            for entry in state.entries() {
                // Unmerged entries differ from any other.
                let id = (entry.stage_raw() == 0).then_some((entry.id, entry.mode));
                entries.entry(entry.path(state)).or_default()[index] = id.or(Some((
                    gix::ObjectId::null(entry.id.kind()),
                    EntryMode::COMMIT,
                )));
            }
        }
        let mut recorded = Recorded(HashMap::new());
        let differing = entries
            .into_iter()
            .filter(|(_, [a, b, c])| a != b || b != c)
            .map(|(path, _)| path);
        recorded.add(workdir, differing)?;
        Ok(recorded)
    }

    /// Record `paths` and their parents, unless they are recorded.
    fn add<'p>(
        &mut self,
        workdir: &Path,
        paths: impl IntoIterator<Item = &'p BStr>,
    ) -> Result<(), Error> {
        for path in paths {
            for (path, _) in path_and_parents(path) {
                if !self.0.contains_key(path) {
                    self.0
                        .insert(path.to_owned(), Recorded::find(workdir, path)?);
                }
            }
        }
        Ok(())
    }

    fn find(workdir: &Path, path: &BStr) -> Result<Recording, Error> {
        match std::fs::symlink_metadata(worktree_path(workdir, path)?) {
            Ok(metadata) => {
                let kind = listed_kind(&metadata);
                Ok(if kind == ListedKind::Directory {
                    Recording::Directory
                } else {
                    Recording::Other(kind, file_stat(workdir, path, kind)?)
                })
            }
            Err(err) if is_absent(&err) => Ok(Recording::Absent),
            Err(err) => Err(Error::Worktree(err)),
        }
    }

    /// Fail with [`Error::ChangedMeanwhile`] if what the checkout removes, writes or replaces,
    /// or a parent of it, is no longer what it was.
    fn check(&self, workdir: &Path, plan: &Plan) -> Result<(), Error> {
        let changed = |path: &BStr| Error::ChangedMeanwhile {
            path: path.to_owned(),
        };
        let paths = plan
            .removals
            .iter()
            .map(|removal| removal.path.as_bstr())
            .chain(plan.writes.iter().flat_map(|write| {
                std::iter::once(write.path.as_bstr())
                    .chain(write.clear.as_ref().map(|clear| clear.as_bstr()))
            }));
        let mut checked = HashSet::new();
        for path in paths {
            for (path, _) in path_and_parents(path) {
                if !checked.insert(path) {
                    continue;
                }
                let before = self.0.get(path).ok_or_else(|| changed(path))?;
                if Recorded::find(workdir, path)? != *before {
                    return Err(changed(path));
                }
            }
        }
        for listing in &plan.replacements {
            let path = listing.path.as_bstr();
            let now = match list_directory(workdir, path) {
                Ok(now) => now,
                Err(Error::Worktree(_)) => return Err(changed(path)),
                Err(err) => return Err(err),
            };
            let key = |items: &[Listed]| {
                let mut key: Vec<(BString, ListedKind, Option<Stat>)> = items
                    .iter()
                    .map(|item| (item.path.clone(), item.kind, item.stat))
                    .collect();
                key.sort_by(|a, b| a.0.cmp(&b.0));
                key
            };
            if key(&now.items) != key(&listing.items) {
                return Err(changed(path));
            }
        }
        Ok(())
    }
}

/// Whether `name` may be the directory of a repository: `.git` in any ASCII case, and off Unix
/// its NTFS short name.
fn is_git_dir_name(name: &BStr) -> bool {
    name.eq_ignore_ascii_case(b".git") || (!cfg!(unix) && name.eq_ignore_ascii_case(b"git~1"))
}

/// Whether a directory (not a symbolic link) is at `path`, with directories at its parents.
fn is_directory(workdir: &Path, path: &BStr) -> Result<bool, Error> {
    for (name, _) in path_and_parents(path) {
        match std::fs::symlink_metadata(worktree_path(workdir, name)?) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Ok(false),
            Err(err) if is_absent(&err) => return Ok(false),
            Err(err) => return Err(Error::Worktree(err)),
        }
    }
    Ok(true)
}

/// List the directory `path` of the worktree, checking with `lstat` from the root that it and
/// its parents are directories. Symbolic links are listed themselves, never followed.
///
/// A directory that cannot be read, or an entry that disappears while it is listed, fails with
/// [`Error::Worktree`]: taking the directory for empty would let a checkout go ahead that then
/// stops when it cannot remove the directory.
fn list_directory(workdir: &Path, path: &BStr) -> Result<Listing, Error> {
    for (name, _) in path_and_parents(path) {
        let metadata =
            std::fs::symlink_metadata(worktree_path(workdir, name)?).map_err(Error::Worktree)?;
        if !metadata.is_dir() {
            return Err(Error::Worktree(std::io::Error::other(format!(
                "'{name}' is no longer a directory"
            ))));
        }
        if is_reparse_point(&metadata) {
            return Err(Error::Unsupported(format!(
                "'{name}', in the way of a file of the target tree, is a reparse point"
            )));
        }
    }
    let mut items = Vec::new();
    list_into(workdir, path, &mut items)?;
    Ok(Listing {
        path: path.to_owned(),
        items,
    })
}

fn list_into(workdir: &Path, dir: &BStr, items: &mut Vec<Listed>) -> Result<(), Error> {
    for name in read_names(&worktree_path(workdir, dir)?).map_err(Error::Worktree)? {
        let path = join(dir, name.as_bstr());
        let metadata = std::fs::symlink_metadata(worktree_path(workdir, path.as_bstr())?)
            .map_err(Error::Worktree)?;
        let kind = listed_kind(&metadata);
        items.push(Listed {
            path: path.clone(),
            kind,
            stat: file_stat(workdir, path.as_bstr(), kind)?,
        });
        if kind == ListedKind::Directory {
            list_into(workdir, path.as_bstr(), items)?;
        }
    }
    Ok(())
}

/// The names of the entries of the directory `dir`, in the order `read_dir` returns them.
fn read_names(dir: &Path) -> std::io::Result<Vec<BString>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        let name = gix::path::os_str_into_bstr(&name)
            .map_err(|_| std::io::Error::other("a name that is not valid Unicode"))?;
        names.push(name.to_owned());
    }
    Ok(names)
}

fn join(dir: &BStr, name: &BStr) -> BString {
    let mut path = BString::from(dir);
    path.push(b'/');
    path.extend_from_slice(name);
    path
}

/// Refuse a replacement that gitperoxide does not handle: what [`check_listed_kinds`] refuses,
/// and with [`Mode::Force`], a repository (`.git`), which git removes with all its history.
/// Safe refuses the last as a loss before.
fn check_replacement(listing: &Listing, mode: Mode) -> Result<(), Error> {
    check_listed_kinds(listing)?;
    let dir = &listing.path;
    for item in &listing.items {
        let path = &item.path;
        if mode == Mode::Force && is_git_dir_name(split_parent(path.as_bstr()).1) {
            return Err(Error::Unsupported(format!(
                "the repository '{path}' in the directory '{dir}', in the way of a file of the \
                 target tree"
            )));
        }
    }
    Ok(())
}

/// Refuse a listed directory with entries that are neither files, directories nor symbolic
/// links, and off Unix, with symbolic links and reparse points, which Windows removes in other
/// ways.
fn check_listed_kinds(listing: &Listing) -> Result<(), Error> {
    let dir = &listing.path;
    for item in &listing.items {
        let path = &item.path;
        match item.kind {
            ListedKind::Other => {
                return Err(Error::Unsupported(format!(
                    "'{path}' in the directory '{dir}', in the way of a file of the target tree, \
                     is neither a file, a directory nor a symbolic link"
                )));
            }
            ListedKind::ReparsePoint => {
                return Err(Error::Unsupported(format!(
                    "'{path}' in the directory '{dir}', in the way of a file of the target tree, \
                     is a reparse point"
                )));
            }
            ListedKind::Symlink if !cfg!(unix) => {
                return Err(Error::Unsupported(format!(
                    "the symbolic link '{path}' in the directory '{dir}', in the way of a file of \
                     the target tree, on this platform"
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Empty and remove the directory of `listing`, removing only what was listed, in the order it
/// was listed, and stop at the first entry that cannot be removed.
///
/// The worktree may have changed since it was listed, so the parents are checked again with
/// `lstat` from the root, and each directory is read again before anything in it is removed: its
/// names must be the listed ones in the listed order, leaving out those that are gone (files of
/// removed paths, and directories that became empty and were removed with them). Otherwise
/// nothing in that directory is removed. Each entry must still be of the listed kind right
/// before it is removed or entered. Gone directories are not entered. If the directory itself or
/// one of its parents is gone, there is nothing to do; a parent that is not a directory stops.
///
/// git removes the same entries in the order it reads them when it writes the file, and stops at
/// the first it cannot remove. Reading again and comparing makes this stop where git stops, or
/// before: what is removed is never more than git removes.
fn empty_directory(workdir: &Path, listing: &Listing) -> Result<(), PathError> {
    let dir = listing.path.as_bstr();
    for (name, _) in path_and_parents(dir) {
        match std::fs::symlink_metadata(absolute(workdir, name)?) {
            Ok(metadata) if metadata.is_dir() => {}
            // Gone with the directories that the removal of files left empty, or never there:
            // writing the file creates its parents again.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Ok(_) => return Err(changed(name)),
            Err(error) => {
                return Err(PathError {
                    path: name.to_owned(),
                    error,
                });
            }
        }
    }
    let mut children: HashMap<&BStr, Vec<&Listed>> = HashMap::new();
    for item in &listing.items {
        let (parent, _) = split_parent(item.path.as_bstr());
        children.entry(parent).or_default().push(item);
    }
    remove_listed(workdir, dir, &children)?;
    std::fs::remove_dir(absolute(workdir, dir)?).map_err(|error| PathError {
        path: dir.to_owned(),
        error,
    })
}

/// Remove the listed entries of `dir`, as [`empty_directory`] describes.
fn remove_listed(
    workdir: &Path,
    dir: &BStr,
    children: &HashMap<&BStr, Vec<&Listed>>,
) -> Result<(), PathError> {
    let names = read_names(&absolute(workdir, dir)?).map_err(|error| PathError {
        path: dir.to_owned(),
        error,
    })?;
    let name_of = |item: &Listed| split_parent(item.path.as_bstr()).1.to_owned();
    let present: Vec<&Listed> = children
        .get(dir)
        .into_iter()
        .flatten()
        .copied()
        .filter(|item| names.contains(&name_of(item)))
        .collect();
    if present
        .iter()
        .map(|item| name_of(item))
        .ne(names.iter().cloned())
    {
        return Err(changed(dir));
    }
    for item in present {
        let path = item.path.as_bstr();
        // Right before the entry is removed or entered, as git checks it.
        let same_kind = std::fs::symlink_metadata(absolute(workdir, path)?)
            .is_ok_and(|metadata| listed_kind(&metadata) == item.kind);
        if !same_kind {
            return Err(changed(path));
        }
        let result = if item.kind == ListedKind::Directory {
            remove_listed(workdir, path, children)?;
            std::fs::remove_dir(absolute(workdir, path)?)
        } else {
            std::fs::remove_file(absolute(workdir, path)?)
        };
        result.map_err(|error| PathError {
            path: path.to_owned(),
            error,
        })?;
    }
    Ok(())
}

fn changed(path: &BStr) -> PathError {
    PathError {
        path: path.to_owned(),
        error: std::io::Error::other("changed since the worktree was checked"),
    }
}

fn absolute(workdir: &Path, path: &BStr) -> Result<PathBuf, PathError> {
    worktree_path(workdir, path).map_err(|_| PathError {
        path: path.to_owned(),
        error: std::io::Error::other("path is not valid on this platform"),
    })
}

pub(crate) fn worktree_path(workdir: &Path, path: &BStr) -> Result<PathBuf, Error> {
    let relative =
        gix::path::from_bstr(path).map_err(|err| Error::Worktree(std::io::Error::other(err)))?;
    Ok(workdir.join(relative))
}

/// Refuse to write or remove files whose paths Git for Windows cannot use.
///
/// Without `core.longPaths`, git refuses paths of `MAX_PATH` (260) characters or more, and
/// directories of 248 or more, as Windows APIs without the long path prefix do. The standard
/// library adds that prefix, so gitperoxide could write and remove such files where git fails.
/// Paths of 248 characters or more are refused, which covers the directories they need; it
/// refuses some files of 248 to 259 characters that git writes.
fn check_path_lengths(repo: &gix::Repository, workdir: &Path, plan: &Plan) -> Result<(), Error> {
    if !cfg!(windows)
        || repo
            .config_snapshot()
            .boolean("core.longPaths")
            .unwrap_or(false)
    {
        return Ok(());
    }
    // Git for Windows works with the long form of the current directory, while the worktree
    // path may hold 8.3 short names; the longer of the two forms is counted.
    let long_workdir = std::fs::canonicalize(workdir).map_err(Error::Worktree)?;
    let paths = plan
        .writes
        .iter()
        .map(|write| write.path.as_bstr())
        .chain(plan.removals.iter().map(|removal| removal.path.as_bstr()))
        .chain(plan.replacements.iter().flat_map(|listing| {
            std::iter::once(listing.path.as_bstr())
                .chain(listing.items.iter().map(|item| item.path.as_bstr()))
        }));
    for path in paths {
        let absolute =
            std::path::absolute(worktree_path(workdir, path)?).map_err(Error::Worktree)?;
        let long = worktree_path(&long_workdir, path)?;
        if too_long_without_long_paths(&absolute.to_string_lossy())
            || too_long_without_long_paths(&long.to_string_lossy())
        {
            return Err(Error::Unsupported(format!(
                "the path '{path}', too long for Windows without core.longPaths"
            )));
        }
    }
    Ok(())
}

/// Whether the absolute Windows path `path` reaches the length from which Git for Windows
/// refuses to create a directory without `core.longPaths`. The length counts UTF-16 units
/// without the long path prefix.
fn too_long_without_long_paths(path: &str) -> bool {
    const MAX_DIRECTORY_PATH: usize = 260 - 12;
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    path.encode_utf16().count() >= MAX_DIRECTORY_PATH
}

/// Whether `err` means that nothing exists at the path, including because a parent is a file.
pub(crate) fn is_absent(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn sizes_compare_as_git_records_them() {
        use super::index_size;
        assert_eq!(index_size(0), 0);
        assert_eq!(index_size(12), 12);
        assert_eq!(index_size((1 << 32) + 12), 12);
        assert_eq!(index_size(1 << 32), 0x8000_0000);
        assert_eq!(index_size(3 << 32), 0x8000_0000);
    }

    use super::*;

    /// The decision and the kept metadata for each kind of file that gix-status found unchanged
    /// ([`Seen::Fresh`]): reproducible or not, racy or touched, in both modes, with the target
    /// tree having the path as the index has it or not.
    #[test]
    fn files_found_unchanged_are_classified_and_kept() {
        use gix::index::entry::Stat;

        let recorded = Stat {
            size: 4,
            ..Default::default()
        };
        let fresh_stat = Stat {
            size: 4,
            ino: 9,
            ..Default::default()
        };
        let mut state = gix::index::State::new(gix::hash::Kind::Sha1);
        state.dangerously_push_entry(
            recorded,
            gix::ObjectId::null(gix::hash::Kind::Sha1),
            Flags::empty(),
            EntryMode::FILE,
            "k".into(),
        );
        let entry = &state.entries()[0];
        #[derive(Debug, PartialEq)]
        enum Kept {
            Refreshed,
            Outdated,
            Smudged,
        }
        // reproducible, racy, mode, same as target => state, touched, kept stat
        #[rustfmt::skip]
        let table = [
            (true, false, Mode::Safe, true, Worktree::Unchanged, false, Kept::Refreshed),
            (true, false, Mode::Safe, false, Worktree::Unchanged, false, Kept::Refreshed),
            (true, true, Mode::Safe, true, Worktree::Unchanged, false, Kept::Refreshed),
            (false, false, Mode::Safe, true, Worktree::Modified, false, Kept::Outdated),
            (false, false, Mode::Safe, false, Worktree::Modified, false, Kept::Outdated),
            // A racy file that a filter driver changes, as in
            // `racy_files_that_a_clean_driver_changes_stay_shown_as_changed`.
            (false, true, Mode::Safe, true, Worktree::Modified, false, Kept::Smudged),
            (false, true, Mode::Safe, false, Worktree::Modified, false, Kept::Smudged),
            (true, false, Mode::Force, true, Worktree::Unchanged, true, Kept::Refreshed),
            (true, false, Mode::Force, false, Worktree::Unchanged, false, Kept::Refreshed),
            (true, true, Mode::Force, true, Worktree::Unchanged, false, Kept::Refreshed),
            (false, false, Mode::Force, true, Worktree::Unchanged, true, Kept::Outdated),
            (false, false, Mode::Force, false, Worktree::Modified, false, Kept::Outdated),
            (false, true, Mode::Force, true, Worktree::Unchanged, false, Kept::Smudged),
            (false, true, Mode::Force, false, Worktree::Modified, false, Kept::Smudged),
        ];
        for (reproducible, racy, mode, same_as_target, state, touched, kept) in table {
            let context =
                format!("reproducible={reproducible} racy={racy} {mode:?} same={same_as_target}");
            let fresh = Fresh {
                conclusive: true,
                stat: fresh_stat,
                racy,
                reproducible,
            };
            assert_eq!(
                classify_fresh(&fresh, mode, same_as_target),
                (state, touched),
                "{context}"
            );
            let seen = Seen::Fresh(fresh);
            let stat = kept_stat(entry, Some(&seen));
            let actual = if stat == fresh_stat {
                Kept::Refreshed
            } else if stat == recorded {
                Kept::Outdated
            } else if stat
                == (Stat {
                    size: 0,
                    ..recorded
                })
            {
                Kept::Smudged
            } else {
                panic!("{context}: {stat:?}")
            };
            assert_eq!(actual, kept, "{context}");
        }
    }

    /// A parent directory that was replaced by a symbolic link after the checks is not followed:
    /// the file is not written, and the directory the link points to is unchanged.
    #[cfg(unix)]
    #[test]
    fn files_are_not_written_through_a_parent_replaced_by_a_symbolic_link() {
        let how = Writing {
            symlinks: true,
            replace: true,
        };
        let root = std::env::temp_dir().join(format!(
            "gitperoxide-engine-parent-link-{}",
            std::process::id()
        ));
        let (workdir, outside) = (root.join("work"), root.join("outside"));
        std::fs::create_dir_all(&workdir).expect("create worktree");
        std::fs::create_dir_all(&outside).expect("create outside");
        std::fs::write(outside.join("f"), "outside\n").expect("write outside");
        std::os::unix::fs::symlink(&outside, workdir.join("d")).expect("create link");

        for (path, mode) in [
            ("d/f", EntryMode::FILE),
            ("d/new/f", EntryMode::FILE_EXECUTABLE),
            ("d/f", EntryMode::SYMLINK),
        ] {
            let write = Write {
                path: path.into(),
                id: gix::ObjectId::null(gix::hash::Kind::Sha1),
                mode,
                clear: None,
            };
            let err =
                write_file(&workdir, &write, Content::Bytes(b"inside\n"), how).expect_err(path);
            assert_eq!(err.kind(), std::io::ErrorKind::NotADirectory, "{path}");
        }
        let gitlink = Write {
            path: "d/sub".into(),
            id: gix::ObjectId::null(gix::hash::Kind::Sha1),
            mode: EntryMode::COMMIT,
            clear: None,
        };
        let err = write_gitlink(&workdir, &gitlink, how).expect_err("a submodule");
        assert_eq!(err.kind(), std::io::ErrorKind::NotADirectory);
        // Nor is a submodule's directory removed through it.
        std::fs::create_dir(outside.join("sub")).expect("create outside");
        remove_gitlink(&workdir, "d/sub".into()).expect_err("a parent that is a link");
        std::fs::remove_dir(outside.join("sub")).expect("still there");
        let names: Vec<_> = std::fs::read_dir(&outside)
            .expect("readable")
            .map(|entry| entry.expect("readable").file_name())
            .collect();
        assert_eq!(names, ["f"]);
        assert_eq!(
            std::fs::read_to_string(outside.join("f")).expect("readable"),
            "outside\n"
        );
        std::fs::remove_dir_all(&root).expect("remove the temporary directory");
    }

    /// A link to a directory where an empty directory is removed, or at one of its parents, is
    /// left, and so is the empty directory it points to, and a file found through it. On Windows, `std::fs::remove_dir`
    /// removes a link to a directory; the link here is a junction, which needs no privilege.
    #[test]
    fn links_to_empty_directories_are_not_removed() {
        let root = std::env::temp_dir().join(format!(
            "gitperoxide-engine-rmdir-link-{}",
            std::process::id()
        ));
        let (workdir, outside) = (root.join("work"), root.join("outside"));
        std::fs::create_dir_all(&workdir).expect("create worktree");
        std::fs::create_dir_all(outside.join("x")).expect("create outside");
        link_directory(&outside, &workdir.join("sub"));
        link_directory(&outside, &workdir.join("p"));

        let err = remove_empty_directory(&workdir, "sub".into()).expect_err("a link at the path");
        assert_eq!(err.kind(), std::io::ErrorKind::NotADirectory);
        remove_gitlink(&workdir, "sub".into()).expect_err("a link at the submodule's path");
        remove_empty_directory(&workdir, "p/x".into()).expect_err("a link at a parent");
        for link in ["sub", "p"] {
            let metadata = std::fs::symlink_metadata(workdir.join(link)).expect("still there");
            assert_ne!(listed_kind(&metadata), ListedKind::Directory, "{link}");
        }
        assert!(
            outside.join("x").is_dir(),
            "the directory the link points to"
        );

        // Nor is a file removed through a link at a parent.
        std::fs::write(outside.join("x/f"), "outside\n").expect("write outside");
        let err = remove_file(&workdir, "p/x/f".into()).expect_err("a link at a parent");
        assert!(is_absent(&err), "{err}");
        assert!(outside.join("x/f").is_file(), "the file the link leads to");
        std::fs::remove_file(outside.join("x/f")).expect("remove the outside file");

        std::fs::remove_dir(outside.join("x")).expect("remove the outside directory");
        std::fs::create_dir(workdir.join("e")).expect("create an empty directory");
        remove_empty_directory(&workdir, "e".into()).expect("a directory is removed");
        assert!(!workdir.join("e").exists());
        std::fs::remove_dir_all(&root).expect("remove the temporary directory");
    }

    #[cfg(unix)]
    fn link_directory(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).expect("create link");
    }

    #[cfg(windows)]
    fn link_directory(target: &Path, link: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .expect("run mklink");
        assert!(status.success(), "create junction");
    }

    /// A worktree `work` with the directory `d` (`d/f`, `d/e/g`), next to a directory `outside`
    /// with the same content, under a new temporary directory named after `name`.
    #[cfg(unix)]
    fn worktree_and_outside(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("gitperoxide-engine-{name}-{}", std::process::id()));
        let (workdir, outside) = (root.join("work"), root.join("outside"));
        for base in [&workdir, &outside] {
            std::fs::create_dir_all(base.join("d/e")).expect("create directories");
            std::fs::write(base.join("d/f"), "f\n").expect("write file");
            std::fs::write(base.join("d/e/g"), "g\n").expect("write file");
        }
        (root, workdir, outside)
    }

    #[cfg(unix)]
    fn names_below(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for entry in std::fs::read_dir(dir).expect("readable") {
            let entry = entry.expect("readable");
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().expect("readable").is_dir() {
                names.extend(
                    names_below(&entry.path())
                        .into_iter()
                        .map(|below| format!("{name}/{below}")),
                );
            }
            names.push(name);
        }
        names.sort();
        names
    }

    /// What was listed is removed, and nothing else; a directory that is gone by then, as the
    /// removal of the files of removed paths may leave it, is skipped.
    #[cfg(unix)]
    #[test]
    fn listed_directories_are_emptied_and_removed() {
        let (root, workdir, _) = worktree_and_outside("emptied");
        let listing = list_directory(&workdir, "d".into()).expect("listed");
        assert_eq!(listing.items.len(), 3);
        // The file of a removed path is already gone.
        std::fs::remove_file(workdir.join("d/f")).expect("remove file");
        empty_directory(&workdir, &listing).expect("emptied");
        assert!(!workdir.join("d").exists());
        empty_directory(&workdir, &listing).expect("nothing to do");
        std::fs::remove_dir_all(&root).expect("remove the temporary directory");
    }

    /// A parent of the listed directory that is gone, as the removal of the files of removed
    /// paths leaves `q` of `q/d/x` gone, leaves nothing to do; one that is a file stops.
    #[cfg(unix)]
    #[test]
    fn listed_directories_below_parents_that_are_gone_are_skipped() {
        let (root, workdir, _) = worktree_and_outside("parent-gone");
        std::fs::create_dir(workdir.join("q")).expect("create directory");
        std::fs::rename(workdir.join("d"), workdir.join("q/d")).expect("move directory");
        let listing = list_directory(&workdir, "q/d".into()).expect("listed");
        std::fs::remove_dir_all(workdir.join("q")).expect("remove directory");
        empty_directory(&workdir, &listing).expect("nothing to do");
        std::fs::write(workdir.join("q"), "q\n").expect("write file");
        let err = empty_directory(&workdir, &listing).expect_err("a file at the parent");
        assert_eq!(err.path, "q");
        std::fs::remove_dir_all(&root).expect("remove the temporary directory");
    }

    /// A file added to a listed directory after it was listed stops the removal before anything
    /// in that directory is removed.
    #[cfg(unix)]
    #[test]
    fn directories_that_changed_after_they_were_listed_are_not_emptied() {
        let (root, workdir, _) = worktree_and_outside("added");
        let listing = list_directory(&workdir, "d".into()).expect("listed");
        std::fs::write(workdir.join("d/e/new"), "new\n").expect("write file");
        let err = empty_directory(&workdir, &listing).expect_err("changed");
        assert_eq!(err.path, "d/e");
        // Entries before `d/e` in the order of `read_dir` may be gone, as git removes them too.
        assert_eq!(names_below(&workdir.join("d/e")), ["g", "new"]);
        std::fs::remove_dir_all(&root).expect("remove the temporary directory");
    }

    /// A listed directory, or a parent of the replaced directory, that was replaced by a symbolic
    /// link after it was listed is not followed: the directory the link points to is unchanged.
    #[cfg(unix)]
    #[test]
    fn directories_replaced_by_symbolic_links_after_they_were_listed_are_not_followed() {
        let (root, workdir, outside) = worktree_and_outside("link-below");
        let listing = list_directory(&workdir, "d".into()).expect("listed");
        std::fs::remove_dir_all(workdir.join("d/e")).expect("remove directory");
        std::os::unix::fs::symlink(outside.join("d/e"), workdir.join("d/e")).expect("link");
        let err = empty_directory(&workdir, &listing).expect_err("changed");
        assert_eq!(err.path, "d/e");
        assert_eq!(names_below(&outside), ["d", "d/e", "d/e/g", "d/f"]);
        std::fs::remove_dir_all(&root).expect("remove the temporary directory");

        let (root, workdir, outside) = worktree_and_outside("link-parent");
        std::fs::create_dir(workdir.join("p")).expect("create directory");
        std::fs::rename(workdir.join("d"), workdir.join("p/d")).expect("move directory");
        let listing = list_directory(&workdir, "p/d".into()).expect("listed");
        std::fs::remove_dir_all(workdir.join("p")).expect("remove directory");
        std::os::unix::fs::symlink(&outside, workdir.join("p")).expect("link");
        let err = empty_directory(&workdir, &listing).expect_err("changed");
        assert_eq!(err.path, "p");
        assert_eq!(names_below(&outside), ["d", "d/e", "d/e/g", "d/f"]);
        std::fs::remove_dir_all(&root).expect("remove the temporary directory");
    }

    #[test]
    fn paths_from_the_directory_limit_of_windows_are_too_long() {
        let path = |len: usize| format!(r"C:\{}", "a".repeat(len - 3));
        assert!(!too_long_without_long_paths(&path(247)));
        assert!(too_long_without_long_paths(&path(248)));
        assert!(!too_long_without_long_paths(&format!(r"\\?\{}", path(247))));
        // Characters outside the basic multilingual plane count twice.
        assert!(too_long_without_long_paths(&format!(
            "{}{}",
            path(246),
            '\u{1F600}'
        )));
    }

    fn names(entries: &[&str]) -> Vec<BString> {
        entries.iter().map(|entry| BString::from(*entry)).collect()
    }

    #[test]
    fn a_file_found_only_under_the_removed_name_is_the_removed_file() {
        assert!(only_entry_is(
            &names(&["F", "g"]),
            "f".into(),
            "F".into(),
            false
        ));
    }

    #[test]
    fn a_directory_that_distinguishes_case_lists_the_new_name_too() {
        assert!(!only_entry_is(
            &names(&["F", "f"]),
            "f".into(),
            "F".into(),
            false
        ));
    }

    #[test]
    fn a_file_stored_under_another_case_than_the_removed_name_is_another_file() {
        assert!(!only_entry_is(
            &names(&["fILE"]),
            "file".into(),
            "FILE".into(),
            false
        ));
    }

    /// Unicode's lowercase mapping folds the Kelvin sign into `k`, where NTFS keeps it apart:
    /// the untracked `K` is not taken for the removed file.
    #[test]
    fn names_that_only_unicode_folds_together_count_as_several() {
        assert!(!only_entry_is(
            &names(&["K", "\u{212A}"]),
            "k".into(),
            "\u{212A}".into(),
            false
        ));
        assert!(!only_entry_is(
            &names(&["\u{e5}", "\u{212B}"]),
            "\u{c5}".into(),
            "\u{212B}".into(),
            false
        ));
    }

    /// The final and medial sigma lowercase differently and uppercase alike, as NTFS compares
    /// them: the untracked `kς` is not taken for the removed `\u{212A}σ`.
    #[test]
    fn names_that_only_the_uppercase_mapping_folds_together_count_as_several() {
        assert!(!only_entry_is(
            &names(&["k\u{3C2}", "\u{212A}\u{3C3}"]),
            "k\u{3C3}".into(),
            "\u{212A}\u{3C3}".into(),
            false
        ));
    }

    #[test]
    fn names_that_a_filesystem_may_store_as_gitattributes() {
        for name in [
            ".GITATTRIBUTES",
            ".GitAttributes",
            ".gitattribute\u{17f}",
            ".git\u{200c}attributes",
            "\u{feff}.gitattributes",
        ] {
            assert!(may_be_gitattributes(name.into()), "{name}");
        }
        for name in [".gitattribute", "gitattributes", ".gitattributes~", "x"] {
            assert!(!may_be_gitattributes(name.into()), "{name}");
        }
    }

    #[test]
    fn directories_that_a_filesystem_may_store_as_one() {
        let same = |a: &str, b: &str| may_be_same_dir(a.into(), b.into());
        assert!(same("", ""));
        assert!(same("sub", "SUB"));
        assert!(same("a/B", "A/b"));
        assert!(same("\u{df}", "\u{1e9e}"));
        assert!(same("x/\u{e4}", "x/a\u{308}"));
        assert!(same("k", "\u{212a}"));
        assert!(!same("", "sub"));
        assert!(!same("sub", "sub/x"));
        assert!(!same("sub", "other"));
        assert!(!same("\u{e4}/a", "\u{e4}/b"));
    }
}

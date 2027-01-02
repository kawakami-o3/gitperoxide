//! Applying operations to the index and writing it.

mod deletion;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::index::entry::{Flags, Mode, Stat};
use gix::objs::tree::EntryKind;
use gix::worktree::stack::state::attributes::Source;

use self::deletion::{Deletion, is_exact};
use super::entries::{Entries, Item, check_marks};
use super::names::{self, Folded, Rules, parents};
use super::pattern::{Patterns, Selection};
use super::walk::{self, Walk, Walked};
use super::worktree::{Found, Kind, Worktree, at};
use super::{Error, Operation, Outcome, PathError, Prepare};
use crate::checkout::convert::{self, Converter, Refusal};
use crate::checkout::engine::{self, is_absent, is_reparse_point, worktree_path};
use crate::checkout::filter::{self, Driver};
use crate::checkout::global_attributes;
use crate::checkout::{self, head_tree, index_of_tree, lock_index, peel_to_tree, read_index};
use crate::gitmodules::Gitmodules;
use crate::lookup;
use crate::submodule;

pub(super) fn run(
    prepare: Prepare<'_>,
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<Outcome, Error> {
    use gix::{Count, Progress};

    let Prepare {
        repo,
        operations,
        run_filters,
        skip_hooks,
        discard_staged,
        discard_changes,
        add_ignored,
        add_repositories,
    } = prepare;
    if operations.is_empty() {
        return Ok(Outcome::default());
    }
    let reads_after_removal = operations
        .iter()
        .skip_while(|operation| !matches!(operation, Operation::RemoveFile(_)))
        .any(|operation| {
            matches!(
                operation,
                Operation::Add(_) | Operation::AddAll(_) | Operation::UpdateTracked(_)
            )
        });
    if reads_after_removal {
        return Err(Error::Unsupported(
            "adding files after remove_file() in the same update, as they are deleted at its end; \
             use another update"
                .into(),
        ));
    }
    let workdir = repo.workdir().ok_or(Error::NoWorktree)?;
    crate::git_config::check_storage(repo.config_snapshot().plumbing())
        .map_err(Error::Unsupported)?;
    engine::check_repository(repo)?;
    if !skip_hooks && crate::hooks::exists(repo, "post-index-change").map_err(Error::Unsupported)? {
        return Err(Error::Unsupported(
            "a post-index-change hook, which git would run".into(),
        ));
    }

    let lock = Lock::new(repo, lock_index(repo)?)?;
    let index = read_index(repo)?;
    if index.is_sparse() {
        return Err(Error::Unsupported("a sparse index".into()));
    }

    let attributed = global_attributes::apply(&lookup::current(repo))?;
    let quiet = convert::without_drivers(&attributed)?;
    let options = Options {
        run_filters,
        discard_staged,
        discard_changes,
        add_ignored,
        add_repositories,
    };
    let mut update = Update::new(
        (repo, &attributed, &quiet),
        workdir,
        &index,
        Entries::new(&index),
        options,
        should_interrupt,
    )?;

    let mut progress = progress.add_child("update index".into());
    progress.init(None, gix::progress::count("files"));
    // A worktree that went away during the update looks like one without files.
    let mut finds_missing = false;
    for operation in &operations {
        update.check_interrupt()?;
        match operation {
            Operation::Add(path) => update.add(path.as_bstr())?,
            Operation::AddEntry { path, mode, id } => {
                update.add_entry(path.as_bstr(), *mode, *id)?;
            }
            Operation::Remove(path) => update.remove(path.as_bstr())?,
            Operation::RemoveFile(path) => {
                finds_missing = true;
                update.remove_file(path.as_bstr())?;
            }
            Operation::Reset(target) => update.reset(target, |_, _| true)?,
            Operation::ResetPaths(tree_ish, patterns) => {
                update.reset_paths(*tree_ish, patterns)?;
            }
            Operation::AddAll(patterns) | Operation::UpdateTracked(patterns) => {
                finds_missing = true;
                let untracked = matches!(operation, Operation::AddAll(_));
                update.add_matching(patterns, untracked, &mut || progress.inc())?;
                continue;
            }
        }
        progress.inc();
    }
    if let Some(runner) = update.runner.take() {
        runner.finish()?;
    }
    update.check_interrupt()?;

    let unfiltered = std::mem::take(&mut update.unfiltered);
    let changed = update.entries != Entries::new(&index);
    if changed {
        update.mark_unproven(seconds(lock.locked))?;
        update.check_interrupt()?;
    }
    if finds_missing {
        update.worktree.check_root()?;
    }
    update.check_deletions()?;
    if changed {
        let state = update.entries.select(repo.object_hash(), |_, _| true);
        let time = lock.locked;
        lock.write(repo, state, time)?;
    }
    Ok(Outcome {
        changed,
        unfiltered,
        not_removed: update.delete(),
    })
}

/// The lock of an index, and the times that tell which files changed since it was read.
pub(crate) struct Lock {
    file: gix::lock::File,
    /// The modification time of the lock file.
    locked: SystemTime,
    /// The modification time of the index, if there is one.
    previous: Option<SystemTime>,
}

impl Lock {
    pub(crate) fn new(
        repo: &gix::Repository,
        mut file: gix::lock::File,
    ) -> Result<Lock, checkout::Error> {
        let locked = file
            .with_mut(|file| file.metadata()?.modified())
            .map_err(checkout::Error::boxed(checkout::Error::Lock))?;
        let previous = match std::fs::metadata(repo.index_path()) {
            Ok(metadata) => Some(
                metadata
                    .modified()
                    .map_err(checkout::Error::boxed(checkout::Error::Index))?,
            ),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(checkout::Error::Index(err.into())),
        };
        Ok(Lock {
            file,
            locked,
            previous,
        })
    }

    /// Write `state` as the index, as of `time`.
    fn write(
        self,
        repo: &gix::Repository,
        state: gix::index::State,
        time: SystemTime,
    ) -> Result<(), checkout::Error> {
        engine::write_index(
            repo,
            self.file,
            state,
            Some(index_time(time, self.previous)),
        )
    }

    /// Write `state`, which is `index` after files of the worktree were written, unless they are
    /// the same. As git does, find racy entries whose file has other content, and make them show
    /// it, as their metadata no longer does once the index is newer.
    pub(crate) fn replace(
        mut self,
        repo: &gix::Repository,
        index: &gix::index::State,
        state: &gix::index::State,
    ) -> Result<(), checkout::Error> {
        let entries = Entries::new(state);
        if entries == Entries::new(index) {
            return Ok(());
        }
        let workdir = repo.workdir().ok_or(checkout::Error::NoWorktree)?;
        // Whatever changes from here on counts as changed after the index was written. What was
        // written before does not, so that it need not be compared again and again.
        let time = self
            .file
            .with_mut(|file| {
                use std::io::{Seek, Write};
                file.write_all(b"\0")?;
                file.set_len(0)?;
                file.rewind()?;
                file.metadata()?.modified()
            })
            .map_err(checkout::Error::boxed(checkout::Error::Index))?;
        let failed = |err: checkout::Error| checkout::Error::Index(err.into());
        let attributed = global_attributes::apply(&lookup::current(repo)).map_err(failed)?;
        let quiet = convert::without_drivers(&attributed).map_err(failed)?;
        // Files have changed, so there is no way back.
        let never = AtomicBool::new(false);
        let state = Update::new(
            (repo, &attributed, &quiet),
            workdir,
            index,
            entries,
            Options::default(),
            &never,
        )
        .and_then(|mut update| {
            update.trusts_blobs = false;
            update.mark_unproven(seconds(self.locked))?;
            Ok(update.entries.select(repo.object_hash(), |_, _| true))
        })
        .map_err(checkout::Error::boxed(checkout::Error::Index))?;
        self.write(repo, state, time)
    }
}

/// The modification time for the index: that of its lock, so that whatever changed since counts
/// as changed at or after the index was written.
///
/// gix reads an index again only if its time is newer, so a time that is not is moved behind the
/// one of the previous index, but not into another second, as only seconds are compared.
fn index_time(locked: SystemTime, previous: Option<SystemTime>) -> SystemTime {
    // The resolution of NTFS is 100 ns.
    let step = Duration::from_nanos(if cfg!(windows) { 100 } else { 1 });
    match previous {
        Some(previous) if locked <= previous => {
            let next = previous + step;
            if seconds(next) == seconds(locked) {
                next
            } else {
                locked
            }
        }
        _ => locked,
    }
}

/// The seconds of `time`, as an index stores them.
fn seconds(time: SystemTime) -> u32 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as u32)
}

/// What there is to do for an entry whose path patterns select.
enum Action {
    Remove,
    /// Store the file or symbolic link.
    Store(Kind),
    /// Make it a submodule with this commit.
    Link(gix::ObjectId, Stat),
}

/// What `<path>/.git` leads to.
enum Repository {
    /// There is no `.git`.
    None,
    Unborn,
    Commit(gix::ObjectId),
    Unreadable(Box<dyn std::error::Error + Send + Sync>),
}

/// How [`Update::convert`] converts a file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// To store the result.
    Store,
    /// To compare the result with a blob, where `core.safecrlf` does not count.
    Compare,
}

struct Update<'a> {
    /// What new objects are written with, which may only go to its memory.
    repo: &'a gix::Repository,
    /// `repo` with the global attribute file that git reads, and always with the packs that are
    /// there ([`lookup::current()`]). Used to convert files and to find objects.
    attributed: &'a gix::Repository,
    /// `attributed` without drivers and `core.safecrlf`.
    quiet: &'a gix::Repository,
    workdir: &'a Path,
    worktree: Worktree<'a>,
    /// The index as it was, to tell which entries were racy.
    index: &'a gix::index::State,
    entries: Entries,
    /// The attribute files of `entries`, as they were when attributes were last looked up.
    attributes: gix::index::State,
    /// Whether `entries` got other attribute files since.
    attributes_changed: bool,
    /// Whether a file that has the bytes of its blob counts as unchanged whatever its attributes
    /// are. git converts it, and may find it changed.
    trusts_blobs: bool,
    folded: Option<Folded>,
    rules: Rules,
    /// `core.fileMode`
    executable_bit: bool,
    /// `core.symlinks`
    symlinks: bool,
    /// `core.ignoreCase`
    ignore_case: bool,
    /// Unlike `symlinks`, which falls back to a default, whether `core.symlinks` is set at all.
    symlinks_setting: Option<bool>,
    stat_options: gix::index::entry::stat::Options,
    drivers: HashSet<BString>,
    read_drivers: HashMap<BString, Driver>,
    converter: Option<Converter<'a>>,
    quiet_converter: Option<Converter<'a>>,
    /// The directories whose attribute files were checked.
    checked_dirs: HashSet<BString>,
    temporary: Option<filter::Temporary>,
    runner: Option<filter::Runner<'a>>,
    head: Option<gix::Tree<'a>>,
    run_filters: bool,
    discard_staged: bool,
    discard_changes: bool,
    add_ignored: bool,
    add_repositories: bool,
    should_interrupt: &'a AtomicBool,
    unfiltered: Vec<PathError>,
    deletions: Vec<Deletion>,
}

/// What the caller allows an update.
#[derive(Clone, Copy, Default)]
struct Options {
    run_filters: bool,
    discard_staged: bool,
    discard_changes: bool,
    add_ignored: bool,
    add_repositories: bool,
}

impl<'a> Update<'a> {
    /// `entries` are what the index is to have in place of `index`. The repositories are `repo`,
    /// `attributed` and `quiet`.
    fn new(
        (repo, attributed, quiet): (
            &'a gix::Repository,
            &'a gix::Repository,
            &'a gix::Repository,
        ),
        workdir: &'a Path,
        index: &'a gix::index::State,
        entries: Entries,
        options: Options,
        should_interrupt: &'a AtomicBool,
    ) -> Result<Self, Error> {
        let Options {
            run_filters,
            discard_staged,
            discard_changes,
            add_ignored,
            add_repositories,
        } = options;
        let fs = repo
            .filesystem_options()
            .map_err(Error::boxed(Error::Index))?;
        let config = repo.config_snapshot();
        Ok(Update {
            repo,
            attributed,
            quiet,
            workdir,
            worktree: Worktree::new(repo, workdir, fs.precompose_unicode),
            index,
            attributes: attribute_entries(&entries, repo.object_hash()),
            attributes_changed: false,
            trusts_blobs: true,
            folded: Folded::new(&entries, fs.ignore_case, fs.precompose_unicode),
            entries,
            rules: Rules::new(repo),
            executable_bit: fs.executable_bit,
            symlinks: fs.symlink,
            ignore_case: fs.ignore_case,
            symlinks_setting: config.boolean("core.symlinks"),
            stat_options: quiet.stat_options().map_err(Error::boxed(Error::Index))?,
            drivers: convert::defined_drivers(&config),
            read_drivers: HashMap::new(),
            converter: None,
            quiet_converter: None,
            checked_dirs: HashSet::new(),
            temporary: None,
            runner: None,
            head: None,
            run_filters,
            discard_staged,
            discard_changes,
            add_ignored,
            add_repositories,
            should_interrupt,
            unfiltered: Vec::new(),
            deletions: Vec::new(),
        })
    }

    fn check_interrupt(&self) -> Result<(), Error> {
        if self.should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        Ok(())
    }

    /// Make the entries that `given` select those of `tree_ish`, or of `HEAD`.
    fn reset_paths(
        &mut self,
        tree_ish: Option<gix::ObjectId>,
        given: &[BString],
    ) -> Result<(), Error> {
        let mut selection = Selection::new(given, self.ignore_case, self.worktree.precompose())?;
        let tree = match tree_ish {
            Some(id) => peel_to_tree(self.attributed, id),
            None => head_tree(self.attributed),
        };
        let target = tree
            .and_then(|tree| index_of_tree(self.attributed, tree))
            .map_err(|err| match err {
                checkout::Error::NotATree(_) | checkout::Error::InvalidPath(_) => {
                    Error::Objects(err.into())
                }
                err => err.into(),
            })?;
        self.reset(&target, |path, is_dir| selection.select(path, is_dir))?;
        selection.check_matched()
    }

    /// Make the entries at the paths for which `select` holds those of `target`, the index of a
    /// tree. An entry that has the same blob and mode stays with its metadata and marks, unless it
    /// is intent-to-add. Others get no metadata, and keep the skip-worktree mark, as with git.
    fn reset(
        &mut self,
        target: &gix::index::State,
        mut select: impl FnMut(&BStr, bool) -> bool,
    ) -> Result<(), Error> {
        let target = Entries::new(target);
        let mut paths: BTreeSet<BString> = self
            .entries
            .paths()
            .chain(target.paths())
            .map(ToOwned::to_owned)
            .collect();
        paths.retain(|path| {
            let path = path.as_bstr();
            select(
                path,
                self.entries.is_submodule(path) || target.is_submodule(path),
            )
        });

        // All that is selected goes first, so that what is then in the way is not selected.
        let mut added = Vec::new();
        for path in paths {
            let name = path.as_bstr();
            let prior = self.entries.get(name, 0);
            let mut item = target.get(name, 0).cloned();
            if let (Some(prior), Some(item)) = (prior, &mut item) {
                if prior.id == item.id
                    && prior.mode == item.mode
                    && !prior.flags.contains(Flags::INTENT_TO_ADD)
                {
                    continue;
                }
                if prior.flags.contains(Flags::SKIP_WORKTREE) {
                    item.flags = Flags::SKIP_WORKTREE | Flags::EXTENDED;
                }
            }
            self.note_attributes(name);
            self.entries.remove(name);
            if let Some(item) = item {
                added.push((path, item));
            }
        }
        for (path, item) in added {
            let replaced = self.entries.in_the_way(path.as_bstr(), false);
            for (gone, stage) in &replaced {
                let gone = gone.as_bstr();
                let entry = self
                    .entries
                    .get(gone, *stage)
                    .expect("found before")
                    .clone();
                check_marks(gone, &entry, true)?;
                if !self.discard_staged
                    && !entry.flags.contains(Flags::INTENT_TO_ADD)
                    && !self.is_in_head(gone, &entry)?
                {
                    return Err(Error::StagedChanges(gone.to_owned()));
                }
            }
            self.put(path.as_bstr(), item, &replaced);
        }
        Ok(())
    }

    fn add(&mut self, path: &BStr) -> Result<(), Error> {
        let given = self.worktree.composed(path);
        self.rules.check(given.as_bstr(), false)?;
        self.add_file(given.as_bstr(), None)
    }

    /// Add what is at `given`. With `walked`, for [`Update::has_directory()`], the walk of the
    /// worktree found it, which does not enter other repositories, and goes by the index as it was
    /// before entries were removed.
    fn add_file(
        &mut self,
        given: &BStr,
        walked: Option<&mut HashMap<BString, bool>>,
    ) -> Result<(), Error> {
        let path = match &self.folded {
            Some(folded) => folded.find(given, &self.entries)?,
            None => given.to_owned(),
        };
        let path = path.as_bstr();
        match walked {
            Some(known) => {
                if !self.has_directory(given, known)? {
                    return Err(Error::NotFound(given.to_owned()));
                }
            }
            None => self.check_parents(given, path)?,
        }
        let Some(found) = self.worktree.lstat(given)? else {
            return Err(Error::NotFound(given.to_owned()));
        };
        if path != given && self.worktree.is_same_file(given, path)? == Some(false) {
            return Err(Error::Unsupported(format!(
                "'{given}' and '{path}', which are different files though the filesystem should \
                 take them for the same name"
            )));
        }
        match found.kind {
            Kind::File | Kind::Symlink => self.store(path, &found),
            Kind::Directory => {
                let id = self.repository_to_add(given, path)?;
                self.link(path, id, found.stat)
            }
            Kind::Other => Err(Error::Unsupported(format!(
                "adding '{given}', which is neither a file nor a symbolic link"
            ))),
        }
    }

    /// The commit with which the directory `given`, `path` in the index, is to be added as a
    /// submodule.
    fn repository_to_add(&self, given: &BStr, path: &BStr) -> Result<gix::ObjectId, Error> {
        if self.entries.has_below(path) {
            return Err(Error::Unsupported(format!(
                "adding the directory '{given}', in which the index has files"
            )));
        }
        if !self.entries.is_submodule(path) && !self.worktree.is_repository(given)? {
            return Err(Error::Unsupported(format!(
                "adding the directory '{given}'"
            )));
        }
        self.commit_to_link(given, path)
    }

    /// The commit of the repository `given`, `path` in the index, which is to be a submodule.
    fn commit_to_link(&self, given: &BStr, path: &BStr) -> Result<gix::ObjectId, Error> {
        if !self.entries.is_submodule(path) && !self.add_repositories {
            return Err(Error::Unsupported(format!(
                "adding the repository '{given}' without add_repositories()"
            )));
        }
        match self.repository(given)? {
            Repository::Commit(id) => Ok(id),
            Repository::None => Err(Error::Unsupported(format!(
                "adding the submodule '{given}', which is not checked out"
            ))),
            Repository::Unborn => Err(Error::Unsupported(format!(
                "adding the repository '{given}', which has no commit"
            ))),
            Repository::Unreadable(err) => Err(unreadable(given, &*err)),
        }
    }

    fn repository(&self, path: &BStr) -> Result<Repository, Error> {
        let dir = self.worktree.path(path)?;
        match std::fs::symlink_metadata(dir.join(".git")) {
            Ok(_) => {}
            Err(err) if is_absent(&err) => return Ok(Repository::None),
            Err(err) => return Err(at(path)(err)),
        }
        Ok(match submodule::head(self.repo, &dir) {
            Ok(submodule::Head::Unborn) => Repository::Unborn,
            Ok(submodule::Head::Commit(id)) => Repository::Commit(id),
            Err(err) => Repository::Unreadable(err),
        })
    }

    /// Make `path` a submodule with the commit `id`.
    fn link(&mut self, path: &BStr, id: gix::ObjectId, stat: Stat) -> Result<(), Error> {
        let replaced = self.entries.replaced_by(path, true)?;
        // What changes in the directory of a submodule is not a change of the entry.
        if replaced.len() == 1
            && self
                .entries
                .get(path, 0)
                .is_some_and(|item| item.mode == Mode::COMMIT && item.id == id)
        {
            return Ok(());
        }
        self.rules.check(path, false)?;
        let item = Item {
            stat,
            id,
            flags: Flags::empty(),
            mode: Mode::COMMIT,
        };
        self.put(path, item, &replaced);
        Ok(())
    }

    /// Store the file or symbolic link `found` as the entry `path`.
    fn store(&mut self, path: &BStr, found: &Found) -> Result<(), Error> {
        // Before a filter driver runs, and whether the file was changed or not, which is not known
        // without comparing it.
        let replaced = self.entries.replaced_by(path, true)?;

        if !cfg!(unix)
            && replaced.len() == 1
            && let Some(item) = self.entries.get(path, 0).cloned()
            && self.is_same_without_mode(path, &item, found, false)?
        {
            return Ok(());
        }
        let prior = self.entries.prior(path).map(|item| item.mode);
        let mode = self.mode_of(path, found, prior)?;
        if let Some(item) = self.entries.get(path, 0)
            && replaced.len() == 1
            && item.mode == mode
            && self.is_unchanged(item, &found.stat)
        {
            return Ok(());
        }
        // An entry that stays may have a name that must not be added.
        self.rules.check(path, found.kind == Kind::Symlink)?;
        let data = self.content(path, found, mode, Purpose::Store)?;
        let id = self
            .repo
            .write_blob(&data)
            .map_err(Error::boxed(Error::Objects))?
            .detach();
        let item = Item {
            stat: found.stat,
            id,
            flags: Flags::empty(),
            mode,
        };
        self.put(path, item, &replaced);
        Ok(())
    }

    /// Whether `found` is what the entry `item` has, where the mode of a file cannot be told, as
    /// it cannot off Unix. The entry of an executable file or a symbolic link that was not changed
    /// stays, then. Right after a checkout, metadata alone does not tell. `exact` is the one of
    /// [`Update::is_unmodified()`].
    fn is_same_without_mode(
        &mut self,
        path: &BStr,
        item: &Item,
        found: &Found,
        exact: bool,
    ) -> Result<bool, Error> {
        let same_kind = match item.mode {
            Mode::FILE | Mode::FILE_EXECUTABLE => found.kind == Kind::File,
            Mode::SYMLINK => found.kind == Kind::Symlink,
            _ => false,
        };
        if !same_kind || item.flags.contains(Flags::INTENT_TO_ADD) {
            return Ok(false);
        }
        // Windows gives no size for a symbolic link, and git records the length of the target.
        if found.kind == Kind::Symlink {
            return self.has_content(path, item, found);
        }
        if !self.has_stat(item, &found.stat) {
            return Ok(false);
        }
        let is_unchanged =
            self.is_unchanged(item, &found.stat) && (!exact || is_exact(&item.stat, &found.stat));
        Ok(is_unchanged || self.has_content(path, item, found)?)
    }

    /// Make the index have what the worktree has at the paths that `given` select, with new files
    /// if `untracked`. `done` is called for each path.
    fn add_matching(
        &mut self,
        given: &[BString],
        untracked: bool,
        done: &mut dyn FnMut(),
    ) -> Result<(), Error> {
        let patterns = Patterns::new(given, self.ignore_case, |path| self.worktree.composed(path))?;
        self.worktree.check_root()?;
        self.check_reachable(&patterns)?;
        self.check_case(&patterns)?;

        // New files are found first, as in git: a directory that a file replaced is one.
        let mut walked = if untracked {
            let rules = (!self.add_ignored)
                .then(|| global_attributes::apply_excludes(&lookup::current(self.repo)))
                .transpose()?;
            let ignored = rules
                .as_ref()
                .map(|(repo, global)| walk::ignore_rules(repo, global, &self.entries))
                .transpose()?;
            Walk {
                worktree: self.worktree,
                entries: &self.entries,
                folded: self.folded.as_ref(),
                patterns: &patterns,
                ignore_case: self.ignore_case,
                ignored,
                should_interrupt: self.should_interrupt,
            }
            .run()?
        } else {
            Walked {
                found: Vec::new(),
                ignored: Vec::new(),
                seen: patterns.unseen(),
            }
        };
        let paths = self.selected_entries(&patterns, &mut walked.seen);
        self.check_matched(&patterns, &walked)?;

        let mut ignored = walked.ignored;
        ignored.retain(|path| {
            patterns
                .named()
                .any(|(_, named)| named.names(path.as_bstr()) && !self.is_entry(named.entry()))
        });
        let actions = self.actions(paths, &patterns, &mut ignored)?;
        if !ignored.is_empty() {
            ignored.sort();
            return Err(Error::Ignored(ignored));
        }

        // Removals come first, so that all files are converted with the attributes that remain.
        for (path, _) in actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Remove))
        {
            self.note_attributes(path.as_bstr());
            self.entries.remove(path.as_bstr());
            done();
        }
        for (path, action) in actions {
            self.check_interrupt()?;
            match action {
                Action::Remove => continue,
                Action::Store(kind) => {
                    // Filter drivers may have run for long since.
                    let found = self.find_entry(path.as_bstr(), &mut HashMap::new())?;
                    let Some(found) = found.filter(|found| found.kind == kind) else {
                        return Err(at(path.as_bstr())(std::io::Error::other(
                            "it was replaced during the update",
                        )));
                    };
                    self.store(path.as_bstr(), &found)?;
                }
                Action::Link(id, stat) => self.link(path.as_bstr(), id, stat)?,
            }
            done();
        }
        let mut directories = HashMap::new();
        for path in walked.found {
            self.check_interrupt()?;
            if self.runner.is_some() {
                // A filter driver may have run for long since the directories were looked at.
                directories.clear();
            }
            self.add_file(path.as_bstr(), Some(&mut directories))?;
            done();
        }
        Ok(())
    }

    /// Refuse patterns that lead through a symbolic link or into a submodule.
    fn check_reachable(&self, patterns: &Patterns) -> Result<(), Error> {
        for (_, named) in patterns.named() {
            for dir in parents(named.literal) {
                let is_link = std::fs::symlink_metadata(self.worktree.path(dir)?)
                    .is_ok_and(|metadata| metadata.is_symlink());
                // `sub/` is the submodule itself.
                let is_below = named.path.len() > dir.len() + 1;
                if is_link || (is_below && self.entries.is_submodule(dir)) {
                    return Err(Error::Beyond {
                        path: named.given.to_owned(),
                        parent: dir.to_owned(),
                    });
                }
            }
        }
        Ok(())
    }

    /// With `core.ignoreCase`, refuse patterns with a name that the index has in another case
    /// only. They would match new files, and not the entries.
    fn check_case(&self, patterns: &Patterns) -> Result<(), Error> {
        let Some(folded) = self.folded.as_ref().filter(|_| self.ignore_case) else {
            return Ok(());
        };
        let differs = |known: Result<Option<BString>, Error>, name: &BStr| match known {
            Ok(known) => known.is_some_and(|known| self.worktree.composed(known.as_bstr()) != name),
            // There are several.
            Err(_) => true,
        };
        for (_, named) in patterns.named() {
            let name = named.whole;
            if !named.icase
                && !name.is_empty()
                && !self.entries.contains(name)
                && !self.entries.has_below(name)
                && (differs(folded.file(name, &self.entries), name)
                    || differs(folded.directory(name, &self.entries), name))
            {
                return Err(Error::Unmatched(named.given.to_owned()));
            }
        }
        Ok(())
    }

    /// The paths of the entries that `patterns` select. The patterns that match entries are noted
    /// in `seen`.
    fn selected_entries(&self, patterns: &Patterns, seen: &mut [bool]) -> Vec<BString> {
        let mut paths: Vec<BString> = Vec::new();
        for path in self.entries.paths() {
            if paths.last().is_some_and(|last| last == path) {
                continue;
            }
            let mut flags = Flags::empty();
            let mut is_dir = false;
            for item in self.entries.at(path) {
                flags |= item.flags;
                is_dir |= item.mode == Mode::COMMIT;
            }
            if flags.contains(Flags::SKIP_WORKTREE) {
                continue;
            }
            let name = names::composed(path, self.worktree.precompose());
            patterns.note(&name, is_dir, seen);
            if !flags.contains(Flags::ASSUME_VALID) && patterns.select(&name, is_dir) {
                paths.push(path.to_owned());
            }
        }
        paths
    }

    /// Whether `path` is that of an entry.
    fn is_entry(&self, path: &BStr) -> bool {
        self.entries.contains(path)
            || self.folded.as_ref().is_some_and(|folded| {
                folded
                    .file(path, &self.entries)
                    .is_ok_and(|known| known.is_some())
            })
    }

    /// Fail if a pattern matched nothing.
    fn check_matched(&self, patterns: &Patterns, walked: &Walked) -> Result<(), Error> {
        for (index, named) in patterns.named() {
            if walked.seen[index] || named.path.is_empty() {
                continue;
            }
            // It is ignored if it is there.
            if named.is_plain
                && !self.is_entry(named.entry())
                && walked
                    .ignored
                    .iter()
                    .any(|path| named.names(path.as_bstr()))
                && self.worktree.lstat(named.path)?.is_some()
            {
                continue;
            }
            return Err(Error::Unmatched(named.given.to_owned()));
        }
        Ok(())
    }

    /// What there is to do for the entries at `paths`. Submodules that are ignored though
    /// `patterns` name them are added to `ignored`.
    ///
    /// What is not there is told by looking for each path, never by what a walk did not find.
    fn actions(
        &self,
        paths: Vec<BString>,
        patterns: &Patterns,
        ignored: &mut Vec<BString>,
    ) -> Result<Vec<(BString, Action)>, Error> {
        let mut actions = Vec::new();
        let mut directories = HashMap::new();
        let mut modules = None;
        for path in paths {
            self.check_interrupt()?;
            let Some(found) = self.find_entry(path.as_bstr(), &mut directories)? else {
                actions.push((path, Action::Remove));
                continue;
            };
            let name = path.as_bstr();
            let action = match found.kind {
                Kind::File | Kind::Symlink if self.is_current(name, &found)? => continue,
                Kind::File | Kind::Symlink => Action::Store(found.kind),
                Kind::Other => {
                    return Err(Error::Unsupported(format!(
                        "'{path}', which is no longer a file or a symbolic link"
                    )));
                }
                Kind::Directory if !self.entries.is_submodule(name) => {
                    if self.worktree.is_repository(name)? {
                        Action::Link(self.commit_to_link(name, name)?, found.stat)
                    } else {
                        Action::Remove
                    }
                }
                Kind::Directory => {
                    let repository = self.repository(name)?;
                    let merged = self.entries.get(name, 0);
                    let id = match &repository {
                        Repository::None | Repository::Unborn if merged.is_some() => continue,
                        Repository::Commit(id) => Some(*id),
                        _ => None,
                    };
                    if merged.is_some_and(|item| id == Some(item.id)) {
                        continue;
                    }
                    if merged.is_some() {
                        let modules = match &modules {
                            Some(modules) => modules,
                            None => modules.insert(self.gitmodules()?),
                        };
                        if modules.ignores_all(name) {
                            if !patterns.name_exactly(self.worktree.composed(name).as_bstr()) {
                                continue;
                            }
                            if !self.add_ignored {
                                ignored.push(path);
                                continue;
                            }
                        }
                    }
                    Action::Link(self.commit_to_link(name, name)?, found.stat)
                }
            };
            actions.push((path, action));
        }
        Ok(actions)
    }

    /// What is in the worktree for the entry `path`. `known` is for [`Update::has_directory()`].
    fn find_entry(
        &self,
        path: &BStr,
        known: &mut HashMap<BString, bool>,
    ) -> Result<Option<Found>, Error> {
        if !self.has_directory(path, known)? {
            return Ok(None);
        }
        self.worktree.lstat(path)
    }

    /// Whether metadata shows that the merged entry `path` is up to date.
    fn is_current(&self, path: &BStr, found: &Found) -> Result<bool, Error> {
        let Some(item) = self.entries.get(path, 0) else {
            return Ok(false);
        };
        if !self.is_unchanged(item, &found.stat) || self.entries.has_below(path) {
            return Ok(false);
        }
        if !cfg!(unix) {
            // The mode cannot be told.
            return Ok(
                found.kind == Kind::File && matches!(item.mode, Mode::FILE | Mode::FILE_EXECUTABLE)
            );
        }
        Ok(self.mode_of(path, found, Some(item.mode))? == item.mode)
    }

    /// Whether the directories above `path` are directories. `known` are those looked at before.
    fn has_directory(
        &self,
        path: &BStr,
        known: &mut HashMap<BString, bool>,
    ) -> Result<bool, Error> {
        for dir in parents(path) {
            let is_dir = match known.get(dir) {
                Some(is_dir) => *is_dir,
                None => {
                    let is_dir = match std::fs::symlink_metadata(self.worktree.path(dir)?) {
                        Ok(metadata) if is_reparse_point(&metadata) => {
                            return Err(Error::Unsupported(format!(
                                "'{path}' below '{dir}', which is a symbolic link or a junction"
                            )));
                        }
                        Ok(metadata) => metadata.is_dir(),
                        Err(err) if is_absent(&err) => false,
                        Err(err) => return Err(at(path)(err)),
                    };
                    known.insert(dir.to_owned(), is_dir);
                    is_dir
                }
            };
            if !is_dir {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The submodules of the worktree's `.gitmodules`.
    fn gitmodules(&self) -> Result<Gitmodules, Error> {
        let index = self
            .entries
            .select(self.repo.object_hash(), |path, _| path == ".gitmodules");
        submodule::worktree_gitmodules(self.repo, self.workdir, &index)
            .map_err(|err| Error::Unsupported(format!("the .gitmodules of the worktree: {err}")))
    }

    /// Note that the entry `path` changes, for the attributes that are read from the index.
    fn note_attributes(&mut self, path: &BStr) {
        self.attributes_changed |= is_attribute_file(path);
    }

    fn add_entry(&mut self, path: &BStr, kind: EntryKind, id: gix::ObjectId) -> Result<(), Error> {
        let mode = match kind {
            EntryKind::Blob => Mode::FILE,
            EntryKind::BlobExecutable => Mode::FILE_EXECUTABLE,
            EntryKind::Link => Mode::SYMLINK,
            EntryKind::Commit => Mode::COMMIT,
            EntryKind::Tree => {
                return Err(Error::Unsupported(format!(
                    "adding the tree {id} at '{path}', where the index has files"
                )));
            }
        };
        let path = self.worktree.composed(path);
        let path = path.as_bstr();
        self.rules.check(path, kind == EntryKind::Link)?;
        let valid = id.kind() == self.repo.object_hash()
            && !id.is_null()
            && (kind == EntryKind::Commit
                || lookup::try_find_kind(self.attributed, id)
                    .map_err(Error::boxed(Error::Objects))?
                    == Some(gix::objs::Kind::Blob));
        if !valid {
            return Err(Error::InvalidObject {
                path: path.to_owned(),
                id,
            });
        }
        let item = Item {
            stat: Stat::default(),
            id,
            flags: Flags::empty(),
            mode,
        };
        let replaced = self.entries.replaced_by(path, false)?;
        self.note_attributes(path);
        self.put(path, item, &replaced);
        Ok(())
    }

    fn put(&mut self, path: &BStr, item: Item, replaced: &[(BString, u32)]) {
        let is_submodule = item.mode == Mode::COMMIT;
        // An attribute file that was added from the worktree is read from there.
        for (gone, _) in replaced.iter().filter(|(gone, _)| gone != path) {
            self.note_attributes(gone.as_bstr());
        }
        self.entries.put(path, item, replaced);
        if let Some(folded) = &mut self.folded {
            folded.insert(path, is_submodule);
        }
    }

    fn remove(&mut self, path: &BStr) -> Result<(), Error> {
        let path = self.entry_name(path)?;
        let path = path.as_bstr();
        for item in (0..=3).filter_map(|stage| self.entries.get(path, stage)) {
            check_marks(path, item, false)?;
        }
        if !self.discard_staged && !self.is_kept_elsewhere(path)? {
            return Err(Error::StagedChanges(path.to_owned()));
        }
        self.note_attributes(path);
        self.entries.remove(path);
        Ok(())
    }

    /// Whether removing the entries of `path` loses nothing that is only in the index, as git's
    /// `check_local_mod()` finds out for `git rm --cached`.
    ///
    /// The cheap and certain checks come first, so that a file with a filter driver can be removed
    /// without running it as long as it was committed.
    fn is_kept_elsewhere(&mut self, path: &BStr) -> Result<bool, Error> {
        // Git goes by the submodule of an unmerged path only.
        let ours = || {
            self.entries
                .get(path, 2)
                .filter(|item| item.mode == Mode::COMMIT)
        };
        let Some(item) = self.entries.get(path, 0).or_else(ours).cloned() else {
            return Ok(true);
        };
        if item.flags.contains(Flags::INTENT_TO_ADD) || self.is_in_head(path, &item)? {
            return Ok(true);
        }
        self.rules.check(path, item.mode == Mode::SYMLINK)?;
        if self.is_to_be_deleted(path) {
            return Ok(false);
        }
        let Some(found) = self.worktree.lstat(path)? else {
            return Ok(true);
        };
        if found.kind == Kind::Directory {
            if item.mode != Mode::COMMIT {
                return Ok(true);
            }
            let mut content = std::fs::read_dir(&found.file).map_err(at(path))?;
            // All that the entry has is the id of the commit.
            return Ok(content.next().is_none()
                || matches!(self.repository(path), Ok(Repository::Commit(id)) if id == item.id));
        }
        if item.mode == Mode::COMMIT {
            return Ok(false);
        }
        self.is_unmodified(path, &item, &found, false)
    }

    fn is_in_head(&mut self, path: &BStr, item: &Item) -> Result<bool, Error> {
        let mut tree = match &self.head {
            Some(tree) => tree.clone(),
            None => {
                let id = head_tree(self.attributed)?;
                self.head
                    .insert(
                        self.attributed
                            .find_tree(id)
                            .map_err(Error::boxed(Error::Objects))?,
                    )
                    .clone()
            }
        };
        let mut names = path.split_str("/").peekable();
        while let Some(name) = names.next() {
            let Some((kind, id)) = tree
                .find_entry(name)
                .map(|entry| (entry.mode().kind(), entry.object_id()))
            else {
                return Ok(false);
            };
            if names.peek().is_none() {
                let mode = match kind {
                    EntryKind::Blob => Mode::FILE,
                    EntryKind::BlobExecutable => Mode::FILE_EXECUTABLE,
                    EntryKind::Link => Mode::SYMLINK,
                    EntryKind::Commit => Mode::COMMIT,
                    EntryKind::Tree => return Ok(false),
                };
                return Ok(mode == item.mode && id == item.id);
            }
            // A file or a submodule has nothing below it, and the commit of a submodule is not in
            // this repository.
            if kind != EntryKind::Tree {
                return Ok(false);
            }
            tree = self
                .attributed
                .find_tree(id)
                .map_err(Error::boxed(Error::Objects))?;
        }
        Ok(false)
    }

    /// Refuse `given` if it is not a path of this worktree. `path` is its name in the index.
    fn check_parents(&self, given: &BStr, path: &BStr) -> Result<(), Error> {
        for (dir, name) in parents(given).zip(parents(path)) {
            let beyond = || Error::Beyond {
                path: given.to_owned(),
                parent: dir.to_owned(),
            };
            let absolute = worktree_path(self.workdir, dir)?;
            let metadata = match std::fs::symlink_metadata(&absolute) {
                Ok(metadata) => metadata,
                Err(err) if is_absent(&err) => return Err(Error::NotFound(given.to_owned())),
                Err(err) => return Err(at(given)(err)),
            };
            if !metadata.is_dir()
                || is_reparse_point(&metadata)
                || self.entries.is_submodule(name)
                // Git takes files below as those of this repository if it tracks some of them.
                || (!self.entries.has_below(name) && self.worktree.is_repository(dir)?)
            {
                return Err(beyond());
            }
        }
        Ok(())
    }

    /// The mode for the file or symbolic link `found`, as git's `ce_mode_from_stat()` tells it
    /// from the mode that the index has.
    fn mode_of(&self, path: &BStr, found: &Found, prior: Option<Mode>) -> Result<Mode, Error> {
        if found.kind == Kind::Symlink {
            if !cfg!(unix) {
                return Err(Error::Unsupported(format!(
                    "the symbolic link '{path}' on this platform"
                )));
            }
            return Ok(Mode::SYMLINK);
        }
        if prior == Some(Mode::SYMLINK) {
            if !cfg!(unix) && self.symlinks_setting != Some(false) {
                return Err(Error::Unsupported(format!(
                    "'{path}', which the index has as a symbolic link, on this platform without \
                     core.symlinks=false"
                )));
            }
            if !self.symlinks {
                return Ok(Mode::SYMLINK);
            }
        }
        if !self.executable_bit {
            return Ok(match prior {
                Some(mode @ (Mode::FILE | Mode::FILE_EXECUTABLE)) => mode,
                _ => Mode::FILE,
            });
        }
        if !cfg!(unix) && prior == Some(Mode::FILE_EXECUTABLE) {
            return Err(Error::Unsupported(format!(
                "the executable file '{path}' on this platform without core.fileMode=false"
            )));
        }
        Ok(if found.executable {
            Mode::FILE_EXECUTABLE
        } else {
            Mode::FILE
        })
    }

    /// Whether the metadata of `item` proves that the file with `stat` has its content.
    fn is_unchanged(&self, item: &Item, stat: &Stat) -> bool {
        self.has_stat(item, stat)
            && !item.flags.contains(Flags::INTENT_TO_ADD)
            && !item.stat.is_racy(self.index.timestamp(), self.stat_options)
    }

    /// Whether `item` was recorded with `stat`. A size of zero asks to compare the content, unless
    /// the entry is of an empty file.
    fn has_stat(&self, item: &Item, stat: &Stat) -> bool {
        stat.matches(&item.stat, self.stat_options)
            && (item.stat.size != 0 || item.id == self.repo.object_hash().empty_blob())
    }

    fn blob_id(&self, data: &[u8]) -> Result<gix::ObjectId, Error> {
        gix::objs::compute_hash(self.repo.object_hash(), gix::objs::Kind::Blob, data)
            .map_err(Error::boxed(Error::Objects))
    }

    /// The content of `found` as git stores it for an entry of `mode`.
    fn content(
        &mut self,
        path: &BStr,
        found: &Found,
        mode: Mode,
        purpose: Purpose,
    ) -> Result<Vec<u8>, Error> {
        if found.kind == Kind::Symlink {
            return read_link(&found.file).map_err(at(path));
        }
        if mode != Mode::SYMLINK {
            return self.convert(path, &found.file, purpose);
        }
        // A file with the target of a link, as `core.symlinks=false` has it. Git converts it like
        // any other file, which would change the target.
        let data = std::fs::read(&found.file).map_err(at(path))?;
        self.check_attributes(path)?;
        let (refusal, driver) =
            quiet_converter(&mut self.quiet_converter, self.quiet, &self.attributes)?
                .refusal_and_driver(path, &self.drivers, || Ok(false))?;
        if refusal.is_some()
            || driver.is_some()
            || self.convert_data(path, &data, Purpose::Compare)? != data
        {
            return Err(Error::Unsupported(format!(
                "converting '{path}', which stands for a symbolic link"
            )));
        }
        Ok(data)
    }

    /// The content of the regular file `file`, converted as its attributes say.
    fn convert(&mut self, path: &BStr, file: &Path, purpose: Purpose) -> Result<Vec<u8>, Error> {
        self.check_attributes(path)?;
        // git replaces an expanded `$Id$` of a file in the same way as gix, so it is not refused.
        let (refusal, driver) =
            quiet_converter(&mut self.quiet_converter, self.quiet, &self.attributes)?
                .refusal_and_driver(path, &self.drivers, || Ok(false))?;
        if let Some(refusal) = refusal {
            return Err(Error::Unsupported(refusal.describe(path)));
        }
        let data = match driver {
            Some(name) if !self.run_filters => {
                return Err(Error::Unsupported(Refusal::Driver(name).describe(path)));
            }
            Some(name) => self.clean(path, file, name.as_bstr(), purpose)?,
            None => std::fs::read(file).map_err(at(path))?,
        };
        self.convert_data(path, &data, purpose)
    }

    /// Convert line endings and `ident`.
    fn convert_data(
        &mut self,
        path: &BStr,
        data: &[u8],
        purpose: Purpose,
    ) -> Result<Vec<u8>, Error> {
        let converter = match purpose {
            Purpose::Compare => {
                quiet_converter(&mut self.quiet_converter, self.quiet, &self.attributes)?
            }
            Purpose::Store => match &mut self.converter {
                Some(converter) => converter,
                None => self.converter.insert(Converter::new(
                    self.attributed,
                    &self.attributes,
                    Source::WorktreeThenIdMapping,
                )?),
            },
        };
        let blob = self
            .entries
            .get(path, 0)
            .or_else(|| self.entries.get(path, 2))
            .filter(|item| item.mode != Mode::COMMIT)
            .map(|item| item.id);
        // What this update wrote may only be in the memory of `repo`. The other one finds what was
        // moved into a pack since.
        let (repo, current) = (self.repo, self.attributed);
        Ok(converter.convert_to_git(data, path, &mut |buf| {
            let Some(id) = blob else {
                return Ok(None);
            };
            let blob = repo.find_blob(id).or_else(|_| current.find_blob(id))?;
            buf.extend_from_slice(&blob.data);
            Ok(Some(()))
        })?)
    }

    /// Run the filter driver `name` on `file`.
    fn clean(
        &mut self,
        path: &BStr,
        file: &Path,
        name: &BStr,
        purpose: Purpose,
    ) -> Result<Vec<u8>, Error> {
        engine::read_driver(self.repo, &mut self.read_drivers, name)?;
        let temporary = match &mut self.temporary {
            Some(temporary) => temporary,
            None => self
                .temporary
                .insert(filter::Temporary::create(self.repo.git_dir())?),
        };
        let runner = match &mut self.runner {
            Some(runner) => runner,
            None => self.runner.insert(filter::Runner::new(
                filter::Launch::new(self.repo)?,
                filter::Metadata::default(),
                self.should_interrupt,
            )),
        };
        // One file at a time, removed once read.
        let output = temporary.file(0);
        let cleaned = runner.clean(&self.read_drivers[name], path, file, &output)?;
        let data = match cleaned {
            filter::Cleaned::Converted => std::fs::read(&output),
            filter::Cleaned::NotRun => std::fs::read(file),
            filter::Cleaned::Failed(failure) => {
                if purpose == Purpose::Store {
                    self.unfiltered.push(PathError {
                        path: path.to_owned(),
                        error: std::io::Error::other(failure),
                    });
                }
                std::fs::read(file)
            }
        }
        .map_err(at(path))?;
        std::fs::remove_file(&output).ok();
        Ok(data)
    }

    /// Refuse attribute files that apply to `path` and that git reads in another way than gix.
    ///
    /// This comes before attributes are looked up, so that they are those of the entries.
    fn check_attributes(&mut self, path: &BStr) -> Result<(), Error> {
        if std::mem::take(&mut self.attributes_changed) {
            self.attributes = attribute_entries(&self.entries, self.repo.object_hash());
            self.converter = None;
            self.quiet_converter = None;
            self.checked_dirs.clear();
        }
        let dirs: Vec<BString> = std::iter::once(BStr::new(""))
            .chain(parents(path))
            .filter(|dir| !self.checked_dirs.contains(*dir))
            .map(ToOwned::to_owned)
            .collect();
        let Some(deepest) = dirs.last() else {
            return Ok(());
        };
        // The checks go through the parents of every path of an index.
        let mut index = gix::index::State::new(self.repo.object_hash());
        let null = self.repo.object_hash().null();
        let mut file = deepest.clone();
        if !file.is_empty() {
            file.push(b'/');
        }
        file.push(b'x');
        index.dangerously_push_entry(
            Stat::default(),
            null,
            Flags::empty(),
            Mode::FILE,
            file.as_bstr(),
        );
        for dir in &dirs {
            let name = engine::attributes_path(dir.as_bstr());
            if let Some(range) = self.attributes.entry_range(name.as_bstr()) {
                for entry in &self.attributes.entries()[range] {
                    index.dangerously_push_entry(
                        entry.stat,
                        entry.id,
                        entry.flags,
                        entry.mode,
                        name.as_bstr(),
                    );
                }
            }
        }
        engine::check_attribute_files(self.repo, self.workdir, &[&index])?;
        engine::check_attribute_links(self.workdir, &[&index])?;
        self.checked_dirs.extend(dirs);
        Ok(())
    }

    /// Make git and gix compare the content of files that the metadata of their entries does not
    /// prove to be unchanged, now that the index gets a new time. A recorded size of zero does it.
    ///
    /// `locked` are the seconds of the time at which the index was locked.
    fn mark_unproven(&mut self, locked: u32) -> Result<(), Error> {
        let racy: Vec<(BString, Item)> = self
            .entries
            .merged()
            .filter(|(path, item)| {
                item.mode != Mode::COMMIT
                    && !item.flags.contains(Flags::INTENT_TO_ADD)
                    && item.stat.is_racy(self.index.timestamp(), self.stat_options)
                    && self.is_untouched(path, item)
            })
            .map(|(path, item)| (path.to_owned(), item.clone()))
            .collect();
        let mut unproven = HashSet::new();
        for (path, item) in racy {
            self.check_interrupt()?;
            let proven = match self.is_proven(path.as_bstr(), &item) {
                Err(Error::Interrupted) => return Err(Error::Interrupted),
                proven => proven.unwrap_or(false),
            };
            if !proven {
                unproven.insert(path);
            }
        }
        for (path, item) in self.entries.merged_mut() {
            // A file written since the index was locked may keep an older modification time.
            let is_newer = item.stat.ctime.secs >= locked && item.stat.mtime.secs < locked;
            if item.mode != Mode::COMMIT && (is_newer || unproven.contains(path)) {
                item.stat.size = 0;
            }
        }
        Ok(())
    }

    /// Whether the entry at `path` is the one that the index had.
    fn is_untouched(&self, path: &BStr, item: &Item) -> bool {
        self.index
            .entry_by_path_and_stage(path, gix::index::entry::Stage::Unconflicted)
            .is_some_and(|entry| Item::from(entry) == *item)
    }

    /// Whether git and gix find out about a change of the file at `path` by its metadata, or it
    /// has the content of `item`.
    fn is_proven(&mut self, path: &BStr, item: &Item) -> Result<bool, Error> {
        let Some(found) = self.worktree.lstat(path)? else {
            return Ok(true);
        };
        // The metadata of a symbolic link differs from what git records on Windows.
        let is_comparable = cfg!(unix) || found.kind != Kind::Symlink;
        if is_comparable && !self.has_stat(item, &found.stat) {
            return Ok(true);
        }
        self.has_content(path, item, &found)
    }

    /// Whether `found` has the content of `item`, as it is or converted without a filter driver.
    fn has_content(&mut self, path: &BStr, item: &Item, found: &Found) -> Result<bool, Error> {
        let data = match found.kind {
            Kind::Symlink => read_link(&found.file).map_err(at(path))?,
            Kind::File => std::fs::read(&found.file).map_err(at(path))?,
            _ => return Ok(true),
        };
        let has_bytes = self.blob_id(&data)? == item.id;
        if found.kind == Kind::Symlink || (has_bytes && self.trusts_blobs) {
            return Ok(has_bytes);
        }
        self.check_attributes(path)?;
        let refusal = quiet_converter(&mut self.quiet_converter, self.quiet, &self.attributes)?
            .refusal(path, &self.drivers, || Ok(false))?;
        if refusal.is_some() {
            return Ok(has_bytes && self.trusts_blobs);
        }
        let data = self.convert_data(path, &data, Purpose::Compare)?;
        Ok(self.blob_id(&data)? == item.id)
    }
}

fn quiet_converter<'c, 'a>(
    converter: &'c mut Option<Converter<'a>>,
    quiet: &'a gix::Repository,
    index: &gix::index::State,
) -> Result<&'c mut Converter<'a>, Error> {
    Ok(match converter {
        Some(converter) => converter,
        None => converter.insert(Converter::new(quiet, index, Source::WorktreeThenIdMapping)?),
    })
}

/// An index with the attribute files of `entries` only.
fn attribute_entries(entries: &Entries, object_hash: gix::hash::Kind) -> gix::index::State {
    entries.select(object_hash, |path, _| is_attribute_file(path))
}

/// Whether `path` is that of a `.gitattributes`, in any case, as `core.ignoreCase` has it.
fn is_attribute_file(path: &BStr) -> bool {
    path.rsplit(|&byte| byte == b'/')
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case(b".gitattributes"))
}

fn unreadable(path: &BStr, err: &(dyn std::error::Error + Send + Sync)) -> Error {
    Error::Unsupported(format!("reading the repository '{path}': {err}"))
}

fn read_link(link: &Path) -> std::io::Result<Vec<u8>> {
    let target = std::fs::read_link(link)?;
    let target = gix::path::into_bstr(target).map_err(std::io::Error::other)?;
    // git reads links with `/` on Windows.
    Ok(gix::path::to_unix_separators_on_windows(target)
        .into_owned()
        .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_index_gets_the_time_of_its_lock_or_one_just_after_the_previous_index() {
        let at = |seconds, nanos| UNIX_EPOCH + Duration::new(seconds, nanos);
        let step = if cfg!(windows) { 100 } else { 1 };
        for (locked, previous, expected) in [
            (at(5, 500), None, at(5, 500)),
            (at(5, 500), Some(at(4, 900)), at(5, 500)),
            (at(5, 500), Some(at(5, 500)), at(5, 500 + step)),
            (at(5, 500), Some(at(5, 900)), at(5, 900 + step)),
            // Changes of the second in which the index was locked would be hidden.
            (at(5, 500), Some(at(5, 999_999_999)), at(5, 500)),
            (at(5, 500), Some(at(6, 0)), at(5, 500)),
        ] {
            assert_eq!(index_time(locked, previous), expected);
        }
    }
}

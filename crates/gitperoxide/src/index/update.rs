//! Applying operations to the index and writing it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::index::entry::{Flags, Mode, Stat};
use gix::objs::tree::EntryKind;
use gix::worktree::stack::state::attributes::Source;

use super::entries::{Entries, Item, check_marks};
use super::names::{Folded, Rules, parents};
use super::{Error, Operation, Outcome, PathError, Prepare};
use crate::checkout::convert::{self, Converter, Refusal};
use crate::checkout::engine::{self, index_size, is_absent, is_reparse_point, worktree_path};
use crate::checkout::filter::{self, Driver};
use crate::checkout::{head_tree, lock_index, read_index};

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
    } = prepare;
    if operations.is_empty() {
        return Ok(Outcome::default());
    }
    let workdir = repo.workdir().ok_or(Error::NoWorktree)?;
    crate::git_config::check_ref_storage(repo.config_snapshot().plumbing())
        .map_err(Error::Unsupported)?;
    engine::check_repository(repo)?;
    if !skip_hooks && crate::hooks::exists(repo, "post-index-change").map_err(Error::Unsupported)? {
        return Err(Error::Unsupported(
            "a post-index-change hook, which git would run".into(),
        ));
    }

    let mut lock = lock_index(repo)?;
    let locked = lock
        .with_mut(|file| file.metadata()?.modified())
        .map_err(Error::boxed(Error::Lock))?;
    let previous = match std::fs::metadata(repo.index_path()) {
        Ok(metadata) => Some(metadata.modified().map_err(Error::boxed(Error::Index))?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(Error::Index(err.into())),
    };
    let index = read_index(repo)?;
    if index.is_sparse() {
        return Err(Error::Unsupported("a sparse index".into()));
    }

    let quiet = convert::without_drivers(repo)?;
    let fs = repo
        .filesystem_options()
        .map_err(Error::boxed(Error::Index))?;
    let config = repo.config_snapshot();
    let entries = Entries::new(&index);
    let mut update = Update {
        repo,
        quiet: &quiet,
        workdir,
        index: &index,
        folded: fs.ignore_case.then(|| Folded::new(&entries)),
        entries,
        rules: Rules::new(repo),
        executable_bit: fs.executable_bit,
        symlinks: fs.symlink,
        precompose: fs.precompose_unicode,
        symlinks_setting: config.boolean("core.symlinks"),
        stat_options: repo.stat_options().map_err(Error::boxed(Error::Index))?,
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
        should_interrupt,
        unfiltered: Vec::new(),
    };

    let mut progress = progress.add_child("update index".into());
    progress.init(Some(operations.len()), gix::progress::count("files"));
    for operation in &operations {
        update.check_interrupt()?;
        match operation {
            Operation::Add(path) => update.add(path.as_bstr())?,
            Operation::AddEntry { path, mode, id } => {
                update.add_entry(path.as_bstr(), *mode, *id)?;
            }
            Operation::Remove(path) => update.remove(path.as_bstr())?,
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
        update.mark_unproven(seconds(locked))?;
        update.check_interrupt()?;
        let state = update.entries.into_state(repo.object_hash());
        engine::write_index(repo, lock, state, Some(index_time(locked, previous)))?;
    }
    Ok(Outcome {
        changed,
        unfiltered,
    })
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

/// What `lstat` found at a path to add or remove.
struct Found {
    file: PathBuf,
    kind: Kind,
    executable: bool,
    stat: Stat,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Symlink,
    Directory,
    Other,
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
    repo: &'a gix::Repository,
    /// `repo` without drivers and `core.safecrlf`.
    quiet: &'a gix::Repository,
    workdir: &'a Path,
    /// The index as it was, for the attributes in it and to tell which entries were racy.
    index: &'a gix::index::State,
    entries: Entries,
    /// With `core.ignoreCase`.
    folded: Option<Folded>,
    rules: Rules,
    /// `core.fileMode`
    executable_bit: bool,
    /// `core.symlinks`
    symlinks: bool,
    /// `core.precomposeUnicode`
    precompose: bool,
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
    should_interrupt: &'a AtomicBool,
    unfiltered: Vec<PathError>,
}

impl<'a> Update<'a> {
    fn check_interrupt(&self) -> Result<(), Error> {
        if self.should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        Ok(())
    }

    /// `path` with composed characters where git composes those of its arguments.
    fn composed(&self, path: &BStr) -> BString {
        if cfg!(target_vendor = "apple") && self.precompose {
            gix::utils::str::precompose_bstr(path.into()).into_owned()
        } else {
            path.to_owned()
        }
    }

    fn add(&mut self, path: &BStr) -> Result<(), Error> {
        let given = self.composed(path);
        let given = given.as_bstr();
        self.rules.check(given, false)?;
        let path = match &self.folded {
            Some(folded) => folded.find(given, &self.entries)?,
            None => given.to_owned(),
        };
        let path = path.as_bstr();
        self.check_parents(given, path)?;
        let Some(found) = self.lstat(given)? else {
            return Err(Error::NotFound(given.to_owned()));
        };
        if path != given {
            self.check_same_file(given, path)?;
        }
        match found.kind {
            Kind::File | Kind::Symlink => {}
            Kind::Directory => {
                return Err(Error::Unsupported(format!(
                    "adding the directory '{given}'"
                )));
            }
            Kind::Other => {
                return Err(Error::Unsupported(format!(
                    "adding '{given}', which is neither a file nor a symbolic link"
                )));
            }
        }
        self.rules.check(path, found.kind == Kind::Symlink)?;

        // Before a filter driver runs, and whether the file was changed or not, which is not known
        // without comparing it.
        let replaced = self.entries.replaced_by(path, true)?;

        let prior = self.entries.prior(path).map(|item| item.mode);
        let mode = self.mode_of(path, &found, prior)?;
        if let Some(item) = self.entries.get(path, 0)
            && replaced.len() == 1
            && item.mode == mode
            && self.is_unchanged(item, &found.stat)
        {
            return Ok(());
        }
        let data = self.content(path, &found, mode, Purpose::Store)?;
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
        let path = self.composed(path);
        let path = path.as_bstr();
        self.rules.check(path, kind == EntryKind::Link)?;
        let valid = id.kind() == self.repo.object_hash()
            && !id.is_null()
            && (kind == EntryKind::Commit
                || self
                    .repo
                    .try_find_header(id)
                    .map_err(Error::boxed(Error::Objects))?
                    .is_some_and(|header| header.kind() == gix::objs::Kind::Blob));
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
        self.put(path, item, &replaced);
        Ok(())
    }

    fn put(&mut self, path: &BStr, item: Item, replaced: &[(BString, u32)]) {
        let is_submodule = item.mode == Mode::COMMIT;
        self.entries.put(path, item, replaced);
        if let Some(folded) = &mut self.folded {
            folded.insert(path, is_submodule);
        }
    }

    fn remove(&mut self, path: &BStr) -> Result<(), Error> {
        let path = self.composed(path);
        let path = path.as_bstr();
        if !self.entries.contains(path) {
            return Err(Error::NotInIndex(path.to_owned()));
        }
        for item in (0..=3).filter_map(|stage| self.entries.get(path, stage)) {
            check_marks(path, item, false)?;
        }
        if !self.discard_staged && !self.is_kept_elsewhere(path)? {
            return Err(Error::StagedChanges(path.to_owned()));
        }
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
        let Some(found) = self.lstat(path)? else {
            return Ok(true);
        };
        if found.kind == Kind::Directory {
            if item.mode != Mode::COMMIT {
                return Ok(true);
            }
            let mut content = std::fs::read_dir(&found.file).map_err(at(path))?;
            return Ok(content.next().is_none());
        }
        if item.mode == Mode::COMMIT || found.kind == Kind::Other {
            return Ok(false);
        }
        let mode = self.mode_of(path, &found, Some(item.mode))?;
        if mode != item.mode {
            return Ok(false);
        }
        if self.is_unchanged(&item, &found.stat) {
            return Ok(true);
        }
        let data = self.content(path, &found, mode, Purpose::Compare)?;
        Ok(self.blob_id(&data)? == item.id)
    }

    fn is_in_head(&mut self, path: &BStr, item: &Item) -> Result<bool, Error> {
        let mut tree = match &self.head {
            Some(tree) => tree.clone(),
            None => {
                let id = head_tree(self.repo)?;
                self.head
                    .insert(
                        self.repo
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
                .repo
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
                || (is_repository(&absolute) && !self.entries.has_below(name))
            {
                return Err(beyond());
            }
        }
        Ok(())
    }

    /// Refuse a file whose name differs in case only from the one in the index if both names are
    /// there as separate files, which `core.ignoreCase` says cannot be.
    fn check_same_file(&self, given: &BStr, path: &BStr) -> Result<(), Error> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let id = |path: &BStr| -> Result<_, Error> {
                match std::fs::symlink_metadata(worktree_path(self.workdir, path)?) {
                    Ok(metadata) => Ok(Some((metadata.dev(), metadata.ino()))),
                    Err(err) if is_absent(&err) => Ok(None),
                    Err(err) => Err(at(path)(err)),
                }
            };
            if let (Some(one), Some(other)) = (id(given)?, id(path)?)
                && one != other
            {
                return Err(Error::Unsupported(format!(
                    "'{given}' and '{path}', which are different files though core.ignoreCase is \
                     set"
                )));
            }
        }
        #[cfg(not(unix))]
        let _ = (given, path);
        Ok(())
    }

    fn lstat(&self, path: &BStr) -> Result<Option<Found>, Error> {
        let file = worktree_path(self.workdir, path)?;
        let metadata = match gix::index::fs::Metadata::from_path_no_follow(&file) {
            Ok(metadata) => metadata,
            Err(err) if is_absent(&err) => return Ok(None),
            Err(err) => return Err(at(path)(err)),
        };
        let is_reparse_point = cfg!(windows)
            && std::fs::symlink_metadata(&file)
                .map(|metadata| is_reparse_point(&metadata))
                .map_err(at(path))?;
        let kind = if metadata.is_symlink() {
            Kind::Symlink
        } else if is_reparse_point {
            Kind::Other
        } else if metadata.is_dir() {
            Kind::Directory
        } else if metadata.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        let mut stat =
            Stat::from_fs(&metadata).map_err(|err| at(path)(std::io::Error::other(err)))?;
        stat.size = index_size(metadata.len());
        Ok(Some(Found {
            executable: metadata.is_executable(),
            file,
            kind,
            stat,
        }))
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
        let (refusal, driver) = quiet_converter(&mut self.quiet_converter, self.quiet, self.index)?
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
        let (refusal, driver) = quiet_converter(&mut self.quiet_converter, self.quiet, self.index)?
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
            Purpose::Compare => quiet_converter(&mut self.quiet_converter, self.quiet, self.index)?,
            Purpose::Store => match &mut self.converter {
                Some(converter) => converter,
                None => self.converter.insert(Converter::new(
                    self.repo,
                    self.index,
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
        let repo = self.repo;
        Ok(converter.convert_to_git(data, path, &mut |buf| {
            let Some(id) = blob else {
                return Ok(None);
            };
            buf.extend_from_slice(&repo.find_blob(id)?.data);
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
    fn check_attributes(&mut self, path: &BStr) -> Result<(), Error> {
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
            if let Some(range) = self.index.entry_range(name.as_bstr()) {
                for entry in &self.index.entries()[range] {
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
        let Some(found) = self.lstat(path)? else {
            return Ok(true);
        };
        if !self.has_stat(item, &found.stat) {
            return Ok(true);
        }
        let data = match found.kind {
            Kind::Symlink => read_link(&found.file).map_err(at(path))?,
            Kind::File => std::fs::read(&found.file).map_err(at(path))?,
            _ => return Ok(true),
        };
        if self.blob_id(&data)? == item.id {
            return Ok(true);
        }
        if found.kind == Kind::Symlink {
            return Ok(false);
        }
        self.check_attributes(path)?;
        let refusal = quiet_converter(&mut self.quiet_converter, self.quiet, self.index)?.refusal(
            path,
            &self.drivers,
            || Ok(false),
        )?;
        if refusal.is_some() {
            return Ok(false);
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

/// The error for a failure to read `path` in the worktree.
fn at(path: &BStr) -> impl Fn(std::io::Error) -> Error {
    move |source| Error::Worktree {
        path: Some(path.to_owned()),
        source,
    }
}

/// Whether `dir` is the worktree of a repository. A `.git` file counts even if it leads nowhere,
/// as it may be that of a submodule in the making.
fn is_repository(dir: &Path) -> bool {
    let git = dir.join(".git");
    match std::fs::metadata(&git) {
        Ok(metadata) if metadata.is_dir() => gix::discover::is_git(&git).is_ok(),
        Ok(_) => true,
        Err(_) => false,
    }
}

fn read_link(link: &Path) -> std::io::Result<Vec<u8>> {
    let target = std::fs::read_link(link)?;
    gix::path::into_bstr(target)
        .map(|target| target.into_owned().into())
        .map_err(std::io::Error::other)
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

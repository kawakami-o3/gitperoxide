//! Restoring the files of selected paths, like `git restore`.
//!
//! What is compared, checked and changed is limited to these paths. Three indexes are told apart:
//! the current one, which the worktree is compared with; the one with the entries to restore in
//! place of the selected ones ([`Plan::result`]), which the files are written from; and the one to
//! save, which is the first or the second, or none.

use gix::worktree::stack::state::attributes::Source;

use super::*;
use crate::index;
use crate::index::names::Rules;
use crate::index::pattern::Selection;

/// What to restore.
pub(crate) struct Restore<'a> {
    pub repo: &'a gix::Repository,
    pub workdir: &'a Path,
    /// The lock of the index, held until the end.
    pub lock: gix::lock::File,
    /// The current index, read after `lock` was acquired.
    pub index: gix::index::State,
    /// The index of the tree to restore from. Without one, that is the current index.
    pub source: Option<gix::index::State>,
    /// Restore the entries of the index, too. This needs a `source`.
    pub staged: bool,
    pub selection: Selection,
    pub filters: Filters,
}

/// Restore the files, checking `should_interrupt` until the first change.
pub(crate) fn restore(
    restore: Restore<'_>,
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<Outcome, Error> {
    let Restore {
        repo,
        workdir,
        lock,
        index,
        source,
        staged,
        selection,
        filters,
    } = restore;

    check_repository(repo)?;
    if index.is_sparse() {
        return Err(Error::Unsupported("a sparse index".into()));
    }
    let lock = index::Lock::new(repo, lock)?;
    let selected = select(&index, source.as_ref(), selection)?;
    let is_selected = |path: &BStr| selected.contains(path);
    let current = only(&index, is_selected);
    let target = only(source.as_ref().unwrap_or(&index), is_selected);
    // The names of a tree were checked when it was read. Those of an index may be anything.
    let rules = Rules::new(repo);
    for entry in current.entries() {
        rules
            .check(entry.path(&current), entry.mode == EntryMode::SYMLINK)
            .map_err(|err| Error::InvalidPath(err.into()))?;
    }
    check_entries_to_restore(&current, &target, source.is_some())?;
    let result = match &source {
        Some(_) => {
            check_room(&index, &target, is_selected)?;
            with_entries(&index, &target, is_selected)
        }
        None => index.clone(),
    };

    let fs = repo
        .filesystem_options()
        .map_err(Error::boxed(Error::Status))?;
    let symlinks_setting = repo.config_snapshot().boolean("core.symlinks");
    for (state, what) in [(&current, "index"), (&target, "tree to restore from")] {
        check_entries(state, what, fs.executable_bit, symlinks_setting)?;
    }
    crate::checkout::check_symlinked_gitmodules(&target)?;
    let states = [&target, &current, &current];
    check_recurse(repo, states)?;
    check_gitlinks(states)?;
    let key = |path: &BStr| fs_key(path, fs.ignore_case, fs.precompose_unicode);
    let written_names: HashSet<&BStr> = entry_paths(&target)
        .flat_map(path_and_parents)
        .map(|(name, _)| name)
        .collect();
    check_same_names(
        entry_paths(&result),
        "the index with what is restored",
        key,
        |name| written_names.contains(name),
    )?;
    let near = near(&index, &target, &selected);
    check_file_directory_changes([&target, &near, &near])?;

    // The entries to compare, with the attribute files that apply to them.
    let parents: HashSet<&BStr> = selected
        .iter()
        .flat_map(|path| path_and_parents(path.as_bstr()))
        .filter(|(_, is_dir)| *is_dir)
        .map(|(dir, _)| dir)
        .collect();
    let examined = only(&index, |path| {
        let (dir, name) = split_parent(path);
        is_selected(path) || (name == ".gitattributes" && (dir.is_empty() || parents.contains(dir)))
    });
    check_attribute_files(repo, workdir, &[&target, &examined])?;
    check_attribute_links(workdir, &[&target, &examined])?;

    let drivers = convert::defined_drivers(&repo.config_snapshot());
    let run_drivers = filters.run && !drivers.is_empty();
    // Before anything is compared, as for a checkout.
    let recorded = if run_drivers {
        let mut recorded = Recorded(HashMap::new());
        recorded.add(workdir, selected.iter().map(|path| path.as_bstr()))?;
        Some(recorded)
    } else {
        None
    };
    // The attribute files of the worktree are put into this repository as blobs, in memory only.
    let quiet = convert::without_drivers(&global_attributes::apply(repo)?)?.with_object_memory();
    let changed = with_other_metadata(repo, workdir, &current)?;
    // Attribute files are needed to compare the others.
    let compared = only(&examined, |path| {
        !changed.contains(path) || split_parent(path).1 == ".gitattributes"
    });
    let status = worktree_status(&quiet, &compared, fs.symlink, &drivers, should_interrupt)?;

    let paths = Paths::new(&current, &current, &target);
    let plan = plan(
        &paths,
        workdir,
        (&changed, &status),
        result,
        (fs.ignore_case, fs.precompose_unicode),
    )?;
    check_written_symlinks(&plan, fs.symlink)?;
    check_global_attributes(repo, workdir, &plan)?;
    check_path_lengths(repo, workdir, &plan)?;

    let files: Vec<&Write> = plan
        .writes
        .iter()
        .filter(|write| write.mode != EntryMode::SYMLINK && write.mode != EntryMode::COMMIT)
        .collect();
    // Without symbolic links, git writes these as files.
    let links: Vec<(&BStr, gix::ObjectId)> = target
        .entries()
        .iter()
        .filter(|entry| !fs.symlink && entry.mode == EntryMode::SYMLINK)
        .map(|entry| (entry.path(&target), entry.id))
        .collect();
    let converted: Vec<&BStr> = files
        .iter()
        .map(|write| write.path.as_bstr())
        .chain(links.iter().map(|(path, _)| *path))
        .collect();
    let converted_dirs: BTreeSet<&BStr> = std::iter::once("".into())
        .chain(
            converted
                .iter()
                .flat_map(|path| path_and_parents(path))
                .filter(|(_, is_dir)| *is_dir)
                .map(|(dir, _)| dir),
        )
        .collect();
    // Only the names that may give attributes to the files to convert.
    let is_attribute_file = |path: &BStr| {
        let (dir, name) = split_parent(path);
        may_be_gitattributes(name)
            && converted_dirs
                .iter()
                .any(|other| may_be_same_dir(dir, other))
    };
    check_attribute_names(
        || {
            entry_paths(&plan.result)
                .chain(entry_paths(&index))
                .filter(|path| is_attribute_file(path))
        },
        &converted,
    )?;
    let attributes = attributes_afterwards(
        &quiet,
        workdir,
        &plan,
        if staged { &plan.result } else { &index },
        converted_dirs.iter().copied(),
    )?;
    let mut converter = Converter::new(&quiet, &attributes, Source::IdMapping)?;
    let filtered = check_converted(
        &quiet,
        &mut converter,
        &files,
        &links,
        &drivers,
        run_drivers,
    )?;
    if let Some(path) = filtered
        .keys()
        .find(|path| convert::is_attribute_file(path.as_bstr()))
    {
        return Err(Error::Unsupported(format!(
            "restoring '{path}', which a filter driver converts and git then reads attributes from"
        )));
    }
    if filtered.values().any(|driver| driver == "lfs") {
        let head = repo
            .index_from_tree(&crate::checkout::head_tree(repo)?)
            .map_err(Error::boxed(Error::Objects))?;
        check_lfs_config(repo, workdir, &plan, [&index, &head, &target], false)?;
    }
    let mut read_drivers = HashMap::new();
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
        runner: None,
        launch: Launcher {
            metadata: &filters.metadata,
            should_interrupt,
        },
        recorded: recorded.as_ref(),
        how: Writing {
            symlinks: fs.symlink,
            replace: true,
        },
    }
    .run(progress)?;

    let mut saved = match (&source, staged) {
        (Some(_), false) => return Ok(outcome),
        (_, true) => plan.result,
        (None, false) => index.clone(),
    };
    for (entry, path) in saved.entries_mut_with_paths() {
        if let Some(stat) = written.get(path) {
            entry.stat = *stat;
        }
    }
    lock.replace(repo, &index, &saved)?;
    Ok(outcome)
}

/// The paths of `index` and `source` that `selection` selects.
///
/// Like git, a skip-worktree entry does not count as a match. Restoring one from a tree with other
/// content would write a file that the mark keeps out of the worktree, which is refused.
fn select(
    index: &gix::index::State,
    source: Option<&gix::index::State>,
    mut selection: Selection,
) -> Result<BTreeSet<BString>, Error> {
    let paths: BTreeSet<&BStr> = entry_paths(index)
        .chain(source.into_iter().flat_map(entry_paths))
        .collect();
    let mut selected = BTreeSet::new();
    for path in paths {
        let stage_0 = gix::index::entry::Stage::Unconflicted;
        let entry = index.entry_by_path_and_stage(path, stage_0);
        let wanted = source.and_then(|source| source.entry_by_path_and_stage(path, stage_0));
        let is_dir = [entry, wanted]
            .into_iter()
            .flatten()
            .any(|entry| entry.mode == EntryMode::COMMIT);
        if let Some(entry) = entry.filter(|entry| entry.flags.contains(Flags::SKIP_WORKTREE)) {
            let differs = wanted.is_some_and(|it| it.id != entry.id || it.mode != entry.mode);
            if differs && selection.would_select(path, is_dir) {
                return Err(Error::Unsupported(format!(
                    "restoring '{path}', which is marked skip-worktree, from a tree with other \
                     content"
                )));
            }
            continue;
        }
        if selection.select(path, is_dir) {
            selected.insert(path.to_owned());
        }
    }
    selection.check_each_matched().map_err(Error::Pattern)?;
    Ok(selected)
}

/// The entries of `state` at the paths for which `keep` holds.
fn only(state: &gix::index::State, keep: impl Fn(&BStr) -> bool) -> gix::index::State {
    // A copy keeps the time of the index, which tells which entries are racy.
    let mut state = state.clone();
    state.remove_entries(|_, path, _| !keep(path));
    state
}

/// Refuse selected paths for which there is no file to restore: those that are unmerged in
/// `current` and that `target` does not have merged, and without a tree to restore from, those
/// added with intent-to-add, whose entry would give an empty file.
fn check_entries_to_restore(
    current: &gix::index::State,
    target: &gix::index::State,
    from_tree: bool,
) -> Result<(), Error> {
    for entry in current.entries() {
        let path = entry.path(current);
        if entry.stage_raw() != 0 {
            let stage_0 = gix::index::entry::Stage::Unconflicted;
            if target.entry_by_path_and_stage(path, stage_0).is_none() {
                return Err(Error::UnmergedPath(path.to_owned()));
            }
        } else if !from_tree && entry.flags.contains(Flags::INTENT_TO_ADD) {
            return Err(Error::Unsupported(format!(
                "restoring '{path}' from the index, which was added with intent-to-add and has no \
                 content there; git empties the file"
            )));
        }
    }
    Ok(())
}

/// Refuse a file of `target` where `index` has a path that is not selected below it, or as a file
/// at one of its parents: git drops that entry.
fn check_room(
    index: &gix::index::State,
    target: &gix::index::State,
    is_selected: impl Fn(&BStr) -> bool,
) -> Result<(), Error> {
    let mut files = HashSet::new();
    let mut dirs = HashSet::new();
    for (name, is_dir) in entry_paths(target).flat_map(path_and_parents) {
        if is_dir { &mut dirs } else { &mut files }.insert(name);
    }
    for path in entry_paths(index).filter(|path| !is_selected(path)) {
        let below = path_and_parents(path)
            .find(|(name, is_dir)| *is_dir && files.contains(name))
            .map(|(name, _)| name);
        if dirs.contains(path) || below.is_some() {
            return Err(Error::Unsupported(format!(
                "'{}' changes between a file and a directory, and the index has '{path}', which \
                 is not to be restored",
                below.unwrap_or(path)
            )));
        }
    }
    Ok(())
}

/// `index` with the entries of `target` in place of the selected ones. Those that `target` has as
/// they are keep their metadata and marks.
fn with_entries(
    index: &gix::index::State,
    target: &gix::index::State,
    is_selected: impl Fn(&BStr) -> bool,
) -> gix::index::State {
    let stage_0 = gix::index::entry::Stage::Unconflicted;
    let same = |path: &BStr, entry: &gix::index::Entry, other: &gix::index::State| {
        other
            .entry_by_path_and_stage(path, stage_0)
            .is_some_and(|other| {
                entry.stage_raw() == 0
                    && entry.id == other.id
                    && entry.mode == other.mode
                    && !(entry.flags | other.flags).contains(Flags::INTENT_TO_ADD)
            })
    };
    let mut result = gix::index::State::new(index.object_hash());
    for entry in index.entries() {
        let path = entry.path(index);
        if !is_selected(path) || same(path, entry, target) {
            result.dangerously_push_entry(entry.stat, entry.id, entry.flags, entry.mode, path);
        }
    }
    for entry in target.entries() {
        let path = entry.path(target);
        if !same(path, entry, index) {
            result.dangerously_push_entry(
                Stat::default(),
                entry.id,
                Flags::empty(),
                entry.mode,
                path,
            );
        }
    }
    result.sort_entries();
    result
}

/// The entries of `index` that are selected, or whose name a filesystem may take for a parent of a
/// path of `target` or of a selected path, or for something below one.
fn near(
    index: &gix::index::State,
    target: &gix::index::State,
    selected: &BTreeSet<BString>,
) -> gix::index::State {
    let key = |name: &BStr| fs_key(name, true, true);
    let mut files = HashSet::new();
    let mut names = HashSet::new();
    for path in entry_paths(target).chain(selected.iter().map(|path| path.as_bstr())) {
        files.insert(key(path));
        names.extend(path_and_parents(path).map(|(name, _)| key(name)));
    }
    only(index, |path| {
        names.contains(&key(path))
            || path_and_parents(path).any(|(name, _)| files.contains(&key(name)))
    })
}

/// Decide what happens to each of `paths`, the selected ones, whose `head` is not used. `result` is
/// the index with what is restored.
fn plan(
    paths: &Paths<'_>,
    workdir: &Path,
    (changed, status): (&HashSet<BString>, &HashMap<BString, Seen>),
    result: gix::index::State,
    (ignore_case, precompose_unicode): (bool, bool),
) -> Result<Plan, Error> {
    let mut decisions: Decisions<'_> = BTreeMap::new();
    for &path in &paths.all {
        let current = paths.current(path);
        let target = paths.target(path);
        let is_unchanged = !changed.contains(path)
            && current.is_some_and(|current| current.holds(target))
            && match status.get(path) {
                None => true,
                // Its content was compared, as the metadata does not tell.
                Some(Seen::Fresh(fresh)) => fresh.racy && fresh.conclusive,
                Some(_) => false,
            };
        let worktree = if is_unchanged {
            Worktree::Unchanged
        } else {
            find(workdir, path, paths)?
        };
        if current.is_none() {
            check_new_parents(workdir, path, paths, (ignore_case, precompose_unicode))?;
        }
        decisions.insert(path, (decision::restore(worktree, target), None));
    }
    keep_other_names(workdir, &result, &mut decisions, ignore_case)?;
    check_removed_gitlinks(workdir, paths, &decisions)?;
    check_new_gitlinks(workdir, paths, &decisions, precompose_unicode)?;

    let mut plan = Plan {
        removals: Vec::new(),
        replacements: Vec::new(),
        writes: Vec::new(),
        result,
        touched: Vec::new(),
    };
    for (path, (decision, _)) in decisions {
        match decision {
            Decision::Keep => {}
            Decision::Write => {
                let target = paths
                    .target(path)
                    .expect("only what the source has is written");
                if target.mode != EntryMode::COMMIT && is_directory(workdir, path)? {
                    let listing = list_directory(workdir, path)?;
                    check_replacement(&listing, Mode::Force)?;
                    plan.replacements.push(listing);
                }
                plan.writes.push(Write {
                    path: path.to_owned(),
                    id: target.id,
                    mode: target.mode,
                    clear: None,
                });
            }
            Decision::Remove => plan.removals.push(Removal {
                path: path.to_owned(),
                gitlink: is_gitlink(paths.current(path).and_then(|current| current.entry)),
            }),
            Decision::Unsupported(reason) => {
                return Err(Error::Unsupported(unsupported_reason(path, reason)));
            }
            Decision::Refuse(_) => unreachable!("local changes are discarded"),
        }
    }
    Ok(plan)
}

/// What is at `path`, which differs from what is restored, or may.
fn find(workdir: &Path, path: &BStr, paths: &Paths<'_>) -> Result<Worktree, Error> {
    Ok(match probe(workdir, path)? {
        Probe::Missing => Worktree::Missing,
        Probe::File => Worktree::Modified,
        // Windows removes links to files and to directories in different ways.
        Probe::Symlink if cfg!(unix) => Worktree::Modified,
        Probe::Symlink => {
            return Err(Error::Unsupported(format!(
                "the symbolic link '{path}' in the worktree, on this platform"
            )));
        }
        Probe::Directory => Worktree::Directory { has_files: true },
        // The file is removed first, as the source has a directory there.
        Probe::FileAtParent(parent)
            if paths.target(path).is_some() && paths.is_staged(parent.as_bstr()) =>
        {
            Worktree::Missing
        }
        Probe::FileAtParent(_) | Probe::Other => Worktree::Blocked,
    })
}

/// Refuse to write `path`, which the index does not have, below a directory where the index has a
/// file, as git writes into that directory, or one that the worktree has in another case.
fn check_new_parents(
    workdir: &Path,
    path: &BStr,
    paths: &Paths<'_>,
    (ignore_case, precompose_unicode): (bool, bool),
) -> Result<(), Error> {
    for (dir, _) in path_and_parents(path).filter(|(_, is_dir)| *is_dir) {
        if !is_directory(workdir, dir)? {
            break;
        }
        // The directory of a submodule is checked for itself.
        let is_file = paths
            .current(dir)
            .is_some_and(|current| !is_gitlink(current.entry));
        if is_file {
            return Err(Error::Unsupported(format!(
                "'{dir}' is a file of the index and a directory in the worktree, where '{path}' \
                 is restored"
            )));
        }
        if ignore_case && !has_exact_name(workdir, dir, precompose_unicode)? {
            return Err(Error::Unsupported(format!(
                "the directory '{dir}' of '{path}' exists in the worktree in another case"
            )));
        }
    }
    Ok(())
}

/// Two names may be of one file, whatever the settings say about the filesystem. Where the file of
/// an entry that stays is removed under another name, write that entry, or refuse if it is not
/// selected. Refuse to write a file that is the one of another entry.
fn keep_other_names(
    workdir: &Path,
    result: &gix::index::State,
    decisions: &mut Decisions<'_>,
    ignore_case: bool,
) -> Result<(), Error> {
    // Letters such as `ſ` and `s`, or `ẞ` and `ß`, are the same in one of the cases only.
    let key = |path: &BStr| match path.to_str() {
        Ok(text) => fs_key(
            text.to_lowercase().to_uppercase().as_str().into(),
            true,
            true,
        ),
        Err(_) => fs_key(path, true, true),
    };
    let mut changed: HashMap<BString, Vec<(BString, bool)>> = HashMap::new();
    for (path, (decision, _)) in decisions.iter() {
        if matches!(decision, Decision::Remove | Decision::Write) {
            let is_removed = *decision == Decision::Remove;
            changed
                .entry(key(path))
                .or_default()
                .push(((*path).to_owned(), is_removed));
        }
    }
    for path in entry_paths(result) {
        for (other, is_removed) in changed.get(&key(path)).into_iter().flatten() {
            if other == path || !is_one_file(workdir, path, other.as_bstr(), ignore_case)? {
                continue;
            }
            match decisions.get_mut(path) {
                Some((decision, _)) if *is_removed => {
                    if *decision == Decision::Keep {
                        *decision = Decision::Write;
                    }
                }
                _ => {
                    return Err(Error::Unsupported(format!(
                        "restoring '{other}', whose file is the one of '{path}' in this worktree"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Whether there is a file or symbolic link that has both names, which differ only in case or
/// Unicode composition.
#[cfg(unix)]
fn is_one_file(
    workdir: &Path,
    name: &BStr,
    other: &BStr,
    _ignore_case: bool,
) -> Result<bool, Error> {
    use std::os::unix::fs::MetadataExt;

    let identity = |path: &BStr| match std::fs::symlink_metadata(worktree_path(workdir, path)?) {
        Ok(metadata) if metadata.is_dir() => Ok(None),
        Ok(metadata) => Ok(Some((metadata.dev(), metadata.ino()))),
        Err(err) if is_absent(&err) => Ok(None),
        Err(err) => Err(Error::Worktree(err)),
    };
    let found = identity(name)?;
    Ok(found.is_some() && found == identity(other)?)
}

/// Like on Unix, but the standard library offers no file identity here. So two names count as those
/// of one file if both lead to something, unless a directory lists both.
#[cfg(not(unix))]
fn is_one_file(
    workdir: &Path,
    name: &BStr,
    other: &BStr,
    ignore_case: bool,
) -> Result<bool, Error> {
    // Letters such as the two small sigmas have only their uppercase in common.
    if fs_key(name, true, false) != fs_key(other, true, false)
        && upper_key(name, false) != upper_key(other, false)
    {
        return Ok(false);
    }
    if ignore_case {
        return Ok(true);
    }
    for path in [name, other] {
        match std::fs::symlink_metadata(worktree_path(workdir, path)?) {
            Ok(_) => {}
            Err(err) if is_absent(&err) => return Ok(false),
            Err(err) => return Err(Error::Worktree(err)),
        }
    }
    let ((dir, name), (other_dir, other)) = (split_parent(name), split_parent(other));
    if dir != other_dir {
        return Ok(true);
    }
    let names = entry_names(workdir, dir)?;
    Ok(![name, other]
        .iter()
        .all(|name| names.iter().any(|listed| listed == name)))
}

/// The paths of `index` whose file has other metadata than recorded, or is gone. Like git,
/// restoring writes these without a look at their content. A recorded size of zero stands for
/// unknown content.
fn with_other_metadata(
    repo: &gix::Repository,
    workdir: &Path,
    index: &gix::index::State,
) -> Result<HashSet<BString>, Error> {
    let options = repo.stat_options().map_err(Error::boxed(Error::Status))?;
    let mut paths = HashSet::new();
    for entry in index.entries() {
        if entry.stage_raw() != 0 || entry.mode == EntryMode::COMMIT {
            continue;
        }
        let path = entry.path(index);
        let is_unknown = entry.stat.size == 0 && !entry.id.is_empty_blob();
        let is_same = !is_unknown
            && match gix::index::fs::Metadata::from_path_no_follow(&worktree_path(workdir, path)?) {
                Ok(metadata) => {
                    Stat::from_fs(&metadata).is_ok_and(|stat| stat.matches(&entry.stat, options))
                }
                Err(err) if is_absent(&err) => false,
                Err(err) => return Err(Error::Worktree(err)),
            };
        if !is_same {
            paths.insert(path.to_owned());
        }
    }
    Ok(paths)
}

/// Refuse to change the global attribute file, or the one `info/attributes` leads to, or something
/// that leads to them.
fn check_global_attributes(
    repo: &gix::Repository,
    workdir: &Path,
    plan: &Plan,
) -> Result<(), Error> {
    // Whatever `core.ignoreCase` says, the filesystem may take names for the same.
    let folded = |path: &BStr| fs_key(path, true, true);
    let global = global_attributes::paths_in_worktree(repo, workdir, folded)?;
    let changed = plan
        .removals
        .iter()
        .map(|removal| &removal.path)
        .chain(plan.writes.iter().map(|write| &write.path))
        .find(|path| {
            let path = folded(path.as_bstr());
            global
                .iter()
                .any(|step| *step == path || is_below(step.as_bstr(), path.as_bstr()))
        });
    match changed {
        Some(path) => Err(Error::Unsupported(format!(
            "restoring '{path}', which leads to the global attribute file or to info/attributes"
        ))),
        None => Ok(()),
    }
}

/// The attribute files in `dirs` as git finds them once the files of `plan` were written: those of
/// the worktree, and where it has none, those of the index that is saved. git then compares the
/// files with these, so files written with them are not shown as changed.
///
/// The content of files in the worktree is put into `repo`, which must keep new objects in memory.
fn attributes_afterwards<'a>(
    repo: &gix::Repository,
    workdir: &Path,
    plan: &Plan,
    saved: &gix::index::State,
    dirs: impl Iterator<Item = &'a BStr>,
) -> Result<gix::index::State, Error> {
    let written: HashMap<&BStr, &Write> = plan
        .writes
        .iter()
        .map(|write| (write.path.as_bstr(), write))
        .collect();
    let removed: HashSet<&BStr> = plan
        .removals
        .iter()
        .map(|removal| removal.path.as_bstr())
        .collect();
    let mut attributes = gix::index::State::new(saved.object_hash());
    for dir in dirs {
        let path = attributes_path(dir);
        let path = path.as_bstr();
        let id = if let Some(write) = written.get(path) {
            // A symbolic link was refused, and a submodule is a directory.
            (write.mode != EntryMode::COMMIT).then_some(write.id)
        } else {
            let file = worktree_path(workdir, path)?;
            match std::fs::symlink_metadata(&file) {
                Ok(metadata) if metadata.is_dir() => None,
                Ok(_) if removed.contains(path) => recorded_attributes(saved, path),
                Ok(metadata) if metadata.is_file() => {
                    let data = std::fs::read(&file).map_err(Error::Worktree)?;
                    let id = repo
                        .write_blob(data)
                        .map_err(Error::boxed(Error::Objects))?;
                    Some(id.detach())
                }
                Ok(_) => None,
                Err(err) if is_absent(&err) => recorded_attributes(saved, path),
                Err(err) => return Err(Error::Worktree(err)),
            }
        };
        if let Some(id) = id {
            // gix ignores an attribute file of another mode.
            let mode = EntryMode::FILE;
            attributes.dangerously_push_entry(Stat::default(), id, Flags::empty(), mode, path);
        }
    }
    attributes.sort_entries();
    Ok(attributes)
}

/// The blob that git reads the attribute file `path` from where the worktree has none: that of the
/// entry, or our version of an unmerged one.
fn recorded_attributes(index: &gix::index::State, path: &BStr) -> Option<gix::ObjectId> {
    use gix::index::entry::Stage;

    index
        .entry_by_path_and_stage(path, Stage::Unconflicted)
        .or_else(|| index.entry_by_path_and_stage(path, Stage::Ours))
        .filter(|entry| convert::mode_to_read(entry.mode) == EntryMode::FILE)
        .map(|entry| entry.id)
}

//! The worktree update engine: moves the index and the worktree to a target index after checking
//! that nothing would be lost, and that the change is one gitperoxide supports.
//!
//! All checks run before the first change. The order of the changes follows git: files are
//! removed first, then directories that became empty, then files are written, and the index last.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use gix::Progress;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::index::entry::{Flags, Mode as EntryMode, Stat};

use super::decision::{self, Current, Decision, Tree, Worktree};
use super::{Error, LocalChange, Mode, Outcome, PathError};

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
    for (state, what) in [
        (&index, "index"),
        (head, "tree of HEAD"),
        (&target, "target tree"),
    ] {
        check_entries(state, what)?;
    }

    // The same settings decide how gix-status looks at the worktree.
    let fs = repo
        .filesystem_options()
        .map_err(Error::boxed(Error::Status))?;
    let key = |path: &BStr| fs_key(path, fs.ignore_case, fs.precompose_unicode);
    check_same_names(entry_paths(&target), "the target tree", key)?;
    check_file_directory_changes([&target, &index, head], key)?;

    let status = worktree_status(repo, &index, should_interrupt)?;
    let plan = Plan::new(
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
    )?;
    check_conversions(repo, &plan)?;
    check_path_lengths(repo, workdir, &plan)?;

    if should_interrupt.load(Ordering::Relaxed) {
        return Err(Error::Interrupted);
    }

    let mut files = progress.add_child("checkout".into());
    files.init(
        Some(plan.removals.len() + plan.writes.len()),
        gix::progress::count("files"),
    );

    let mut outcome = Outcome::default();
    remove_files(workdir, &plan, &mut outcome, &mut files);
    let (written, failed) = write_files(repo, workdir, &plan, &mut files);
    outcome.files_written = written.len();
    if !failed.is_empty() {
        // Dropping the lock leaves the index as it was.
        drop(lock);
        return Err(Error::Write {
            failed,
            not_removed: outcome.not_removed,
        });
    }

    write_index(repo, lock, plan.result, &written)?;
    Ok(outcome)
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
}

/// A file to write.
struct Write {
    path: BString,
    id: gix::ObjectId,
    /// A file or symbolic link that is in the way of a parent directory, to remove first.
    clear: Option<BString>,
}

/// The changes to make, as paths relative to the worktree root, and the index to write.
struct Plan {
    /// Paths whose file is removed.
    removals: Vec<BString>,
    /// Files to write.
    writes: Vec<Write>,
    /// The index after the checkout. Entries of written files get their file metadata once they
    /// are written.
    result: gix::index::State,
}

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
        // file whose name differs in case only.
        let mut decisions: BTreeMap<&BStr, (Decision, Option<BString>)> = BTreeMap::new();
        let mut new_paths = Vec::new();
        for &path in &paths.all {
            let current = paths.current(path);
            let head = paths.head.get(path).copied();
            let worktree = match current {
                Some(Current { entry: None, .. }) => match probe(workdir, path)? {
                    Probe::Missing => Worktree::Missing,
                    Probe::File => Worktree::Modified,
                    _ => Worktree::Blocked,
                },
                Some(_) => match status.get(path) {
                    None | Some(Seen::Fresh(_)) => Worktree::Unchanged,
                    Some(Seen::Modified { .. } | Seen::IntentToAdd) => Worktree::Modified,
                    Some(Seen::Removed) => match probe(workdir, path)? {
                        Probe::Missing => Worktree::Missing,
                        _ => Worktree::Blocked,
                    },
                    Some(Seen::Other) => Worktree::Blocked,
                },
                None if head.is_some() => match probe(workdir, path)? {
                    Probe::Missing => Worktree::Missing,
                    Probe::File => Worktree::Untracked,
                    _ => Worktree::Blocked,
                },
                None => {
                    new_paths.push(path);
                    continue;
                }
            };
            let decision = decision::decide(mode, head, current, worktree, paths.target(path));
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
            let (worktree, blocker) = classify_new_path(
                workdir,
                path,
                &removed_by_key,
                &mut checked_dirs,
                ignore_case,
                precompose_unicode,
            )?;
            let decision = decision::decide(mode, None, None, worktree, paths.target(path));
            decisions.insert(path, (decision, blocker));
        }

        for (path, (decision, _)) in &decisions {
            if let Decision::Unsupported(reason) = decision {
                return Err(Error::Unsupported(unsupported_reason(path, *reason)));
            }
        }
        let mut refused: Vec<LocalChange> = Vec::new();
        for (path, (decision, blocker)) in &decisions {
            if let Decision::Refuse(kind) = decision {
                let change = LocalChange {
                    path: blocker.clone().unwrap_or_else(|| (*path).to_owned()),
                    kind: *kind,
                };
                if !refused.contains(&change) {
                    refused.push(change);
                }
            }
        }
        if !refused.is_empty() {
            return Err(Error::LocalChanges(refused));
        }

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
                        clear,
                    });
                }
                Decision::Remove => removals.push(path.to_owned()),
                Decision::Refuse(_) | Decision::Unsupported(_) => {
                    unreachable!("refused before")
                }
            }
        }
        result.sort_entries();
        Ok(Plan {
            removals,
            writes,
            result,
        })
    }
}

/// The file metadata of a kept entry: refreshed if the file is unchanged but the metadata is
/// outdated, and with the size set to zero ("smudged", as git does) if the file was changed in
/// a way the metadata does not show, so that `git status` keeps showing the change after the new
/// index is written. Entries marked assume-unchanged keep outdated metadata, as with git, but
/// are smudged all the same: git smudges them too, and without it a later checkout would not
/// see the change once the mark is cleared.
fn kept_stat(entry: &gix::index::Entry, seen: Option<&Seen>) -> Stat {
    match seen {
        Some(Seen::Modified { smudge: true }) => Stat {
            size: 0,
            ..entry.stat
        },
        Some(Seen::Fresh(stat)) if !entry.flags.contains(Flags::ASSUME_VALID) => *stat,
        _ => entry.stat,
    }
}

fn unsupported_reason(path: &BStr, reason: decision::Unsupported) -> String {
    use decision::Unsupported as U;
    match reason {
        U::Blocked => format!(
            "'{path}' is blocked in the worktree: something other than a file is at it, or \
             something other than a directory at one of its parents"
        ),
        U::UntrackedDirectory => {
            format!("'{path}' is a directory in the worktree, where the target tree has a file")
        }
        U::IntentToAddWithEmptyHead => format!(
            "'{path}' is added with intent-to-add, and the tree of HEAD has it as an empty file"
        ),
        U::IntentToAddWithEmptyTarget => format!(
            "'{path}' is added with intent-to-add, and the target tree has it as an empty file"
        ),
        U::Unmerged => format!("the unmerged path '{path}'"),
    }
}

/// Refuse repository configuration that the checkout does not handle.
fn check_repository(repo: &gix::Repository) -> Result<(), Error> {
    let config = repo.config_snapshot();
    if config.string("extensions.compatObjectFormat").is_some() {
        return Err(Error::Unsupported(
            "repositories with extensions.compatObjectFormat".into(),
        ));
    }
    if config.boolean("core.sparseCheckout").unwrap_or(false) {
        return Err(Error::Unsupported(
            "sparse checkout (core.sparseCheckout)".into(),
        ));
    }
    // git reads the key without a value as `true`, which shares the repository with the group.
    let value = config.string("core.sharedRepository");
    if value.is_none() && config.boolean("core.sharedRepository") == Some(true) {
        return Err(Error::Unsupported(
            "core.sharedRepository without a value".into(),
        ));
    }
    if let Some(value) = value {
        let permissions = gix::config::tree::Core::SHARED_REPOSITORY
            .try_into_shared_repository(Some(value.as_bstr()));
        // The default policy, `umask`, is the default value of the type.
        if !permissions.is_ok_and(|permissions| permissions == Default::default()) {
            return Err(Error::Unsupported(format!("core.sharedRepository={value}")));
        }
    }
    // Linked worktrees use the file of the repository they belong to, as git does.
    let info_attributes = repo.common_dir().join("info").join("attributes");
    match std::fs::symlink_metadata(&info_attributes) {
        Ok(_) => {
            let shown = std::fs::canonicalize(&info_attributes).unwrap_or(info_attributes);
            return Err(Error::Unsupported(format!(
                "attributes in {}, which gix applies with lower precedence than git",
                shown.display()
            )));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(Error::Worktree(err)),
    }
    Ok(())
}

/// Refuse entries the checkout does not handle. `what` names the index.
fn check_entries(index: &gix::index::State, what: &str) -> Result<(), Error> {
    for entry in index.entries() {
        let path = entry.path(index);
        if entry.flags.contains(Flags::SKIP_WORKTREE) {
            return Err(Error::Unsupported(format!(
                "'{path}' is marked skip-worktree"
            )));
        }
        if entry.mode != EntryMode::FILE {
            return Err(Error::Unsupported(format!(
                "'{path}' in the {what} has mode {:o}; only regular files (100644) are supported",
                entry.mode.bits()
            )));
        }
    }
    Ok(())
}

/// Refuse `paths` with two paths that the filesystem would treat as the same path (as `key`
/// predicts it), or a file and a directory that it would treat as the same. `what` names the
/// paths.
fn check_same_names<'a>(
    paths: impl Iterator<Item = &'a BStr>,
    what: &str,
    key: impl Fn(&BStr) -> BString,
) -> Result<(), Error> {
    let mut names: HashMap<BString, (&BStr, bool)> = HashMap::new();
    for path in paths {
        for (name, is_dir) in path_and_parents(path) {
            match names.insert(key(name), (name, is_dir)) {
                Some((other, other_is_dir)) if other != name || other_is_dir != is_dir => {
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

/// Refuse a path that is a file in one of `states` and a directory in another, also when they
/// differ in a way the filesystem ignores. The name is reported as the first of `states` has it.
fn check_file_directory_changes(
    states: [&gix::index::State; 3],
    key: impl Fn(&BStr) -> BString,
) -> Result<(), Error> {
    let mut files = HashSet::new();
    let mut dirs = HashSet::new();
    for state in states {
        for path in entry_paths(state) {
            for (name, is_dir) in path_and_parents(path) {
                if is_dir {
                    dirs.insert(key(name));
                } else {
                    files.insert(key(name));
                }
            }
        }
    }
    for state in states {
        for path in entry_paths(state) {
            for (name, is_dir) in path_and_parents(path) {
                let other_kind = if is_dir { &files } else { &dirs };
                if other_kind.contains(&key(name)) {
                    return Err(Error::Unsupported(format!(
                        "'{name}' changes between a file and a directory"
                    )));
                }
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

/// What gix-status found for an entry of the index.
enum Seen {
    /// The file is unchanged, but its recorded metadata is outdated.
    Fresh(Stat),
    /// The file was changed. With `smudge`, the recorded metadata matches the file, and the
    /// entry is racily clean.
    Modified { smudge: bool },
    /// The file is an intent-to-add file.
    IntentToAdd,
    /// gix-status reports the file as removed: it may be missing, or blocked by something else.
    Removed,
    /// Something other than a regular file is at the path, or the path is unmerged.
    Other,
}

/// Compare the index with the worktree. Entries without changes are left out.
///
/// gix-status skips entries marked assume-unchanged, so it looks at a copy of the index without
/// that mark.
fn worktree_status(
    repo: &gix::Repository,
    index: &gix::index::State,
    should_interrupt: &AtomicBool,
) -> Result<HashMap<BString, Seen>, Error> {
    use gix::status::plumbing::index_as_worktree::{Change, EntryStatus, traits::FastEq};
    use gix::status::plumbing::index_as_worktree_with_renames::{Entry, Recorder};

    let mut examined = index.clone();
    for entry in examined.entries_mut() {
        entry.flags.remove(Flags::ASSUME_VALID);
    }
    let mut recorder = Recorder::default();
    repo.index_worktree_status(
        &examined,
        std::iter::empty::<&BStr>(),
        &mut recorder,
        FastEq,
        NoSubmodules,
        &mut gix::progress::Discard,
        should_interrupt,
        Default::default(),
    )
    .map_err(Error::boxed(Error::Status))?;
    if should_interrupt.load(Ordering::Relaxed) {
        return Err(Error::Interrupted);
    }

    let mut seen = HashMap::new();
    for record in recorder.records {
        let Entry::Modification {
            rela_path, status, ..
        } = record
        else {
            continue;
        };
        let state = match status {
            EntryStatus::NeedsUpdate(stat) => Seen::Fresh(stat),
            EntryStatus::Change(Change::Removed) => Seen::Removed,
            EntryStatus::Change(Change::Modification {
                set_entry_stat_size_zero,
                ..
            }) => Seen::Modified {
                smudge: set_entry_stat_size_zero,
            },
            EntryStatus::IntentToAdd => Seen::IntentToAdd,
            EntryStatus::Change(Change::Type { .. } | Change::SubmoduleModification(_))
            | EntryStatus::Conflict { .. } => Seen::Other,
        };
        seen.insert(rela_path.to_owned(), state);
    }
    Ok(seen)
}

/// Submodules are refused before the worktree is compared, so none is ever asked about.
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
            if !metadata.is_dir() {
                return Ok(Probe::Other);
            }
        } else if metadata.is_file() {
            return Ok(Probe::File);
        } else {
            return Ok(Probe::Other);
        }
    }
    Ok(Probe::Other)
}

/// The worktree state of a path that only the target tree has, and the path of the file or
/// symbolic link in its way, if any.
///
/// With `ignore_case`, the path may name the file of a removed path that differs only in case:
/// that file is removed before the new one is written. A directory of the new path must exist
/// under the very same name, as git refuses to write into a directory whose name differs in case
/// when something untracked keeps it from being removed.
fn classify_new_path(
    workdir: &Path,
    path: &BStr,
    removed_by_key: &HashMap<BString, &BStr>,
    checked_dirs: &mut HashSet<BString>,
    ignore_case: bool,
    precompose_unicode: bool,
) -> Result<(Worktree, Option<BString>), Error> {
    for (name, is_dir) in path_and_parents(path) {
        if is_dir && checked_dirs.contains(name) {
            continue;
        }
        let metadata = match std::fs::symlink_metadata(worktree_path(workdir, name)?) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Worktree::Missing, None));
            }
            Err(err) => return Err(Error::Worktree(err)),
        };
        if is_dir {
            if !metadata.is_dir() {
                return Ok((Worktree::Untracked, Some(name.to_owned())));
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
            return Ok((Worktree::Blocked, None));
        }
        let renamed = removed_by_key
            .get(&fs_key(name, true, false))
            .map(|removed| same_file(workdir, name, removed, &metadata, precompose_unicode))
            .transpose()?
            .unwrap_or(false);
        if renamed {
            return Ok((Worktree::Missing, None));
        }
        return Ok((Worktree::Untracked, Some(name.to_owned())));
    }
    Ok((Worktree::Missing, None))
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

/// Refuse writes that would convert the content of a file.
///
/// Attributes come from the index after the checkout, as git reads them from the index it checks
/// out, and from `.gitattributes` files in the worktree where that index has none, as git also
/// reads those. The worktree still has the `.gitattributes` files that the checkout removes,
/// which git no longer sees when it writes, so removing one is refused.
fn check_conversions(repo: &gix::Repository, plan: &Plan) -> Result<(), Error> {
    use gix::filter::plumbing::pipeline::convert::ToWorktreeOutcome;
    use gix::worktree::stack::state::attributes::Source;

    if plan.writes.is_empty() {
        return Ok(());
    }
    let result = &plan.result;
    // A filesystem that ignores case reads a tracked `.GITATTRIBUTES` as `.gitattributes`, so
    // the worktree may give its content before the checkout; such names are refused, whatever
    // `core.ignoreCase` says.
    let file_name = |path: &BStr| path.rsplit_str("/").next().unwrap_or_default().to_owned();
    let paths = || entry_paths(result).chain(plan.removals.iter().map(|path| path.as_bstr()));
    if let Some(path) = paths().find(|path| {
        let name = file_name(path);
        name != b".gitattributes".as_slice() && may_be_gitattributes(name.as_bstr())
    }) {
        return Err(Error::Unsupported(format!(
            "'{path}', which a filesystem may store as .gitattributes"
        )));
    }
    // For the same reason, a written file must not be in a directory that a filesystem may store
    // as one that holds a tracked `.gitattributes` under another name, whatever `core.ignoreCase`
    // and `core.precomposeUnicode` say. Names with characters other than ASCII are assumed to
    // match, as filesystems fold their case and composition in different ways.
    let attribute_dirs: Vec<&BStr> = paths()
        .filter(|path| file_name(path) == b".gitattributes".as_slice())
        .map(|path| path[..path.len() - b".gitattributes".len()].as_bstr())
        .map(|dir| dir.strip_suffix(b"/").unwrap_or(dir).as_bstr())
        .collect();
    for Write { path, .. } in &plan.writes {
        let dirs = path_and_parents(path.as_bstr())
            .filter(|(_, is_dir)| *is_dir)
            .map(|(dir, _)| dir);
        for dir in dirs {
            if let Some(attribute_dir) = attribute_dirs
                .iter()
                .find(|attribute_dir| **attribute_dir != dir && may_be_same_dir(attribute_dir, dir))
            {
                return Err(Error::Unsupported(format!(
                    "'{path}' is in a directory that a filesystem may store as '{attribute_dir}', \
                     which has a .gitattributes file"
                )));
            }
        }
    }
    if let Some(path) = plan
        .removals
        .iter()
        .find(|path| file_name(path.as_bstr()) == b".gitattributes".as_slice())
    {
        return Err(Error::Unsupported(format!(
            "removing '{path}' while writing files"
        )));
    }
    let mut attributes = repo
        .attributes_only(result, Source::IdMappingThenWorktree)
        .map_err(Error::boxed(Error::Attributes))?;
    let mut matches =
        attributes.selected_attribute_matches(["filter", "ident", "working-tree-encoding"]);
    let mut pipeline = gix::filter::Pipeline::new(
        repo,
        repo.attributes_only(result, Source::IdMappingThenWorktree)
            .map_err(Error::boxed(Error::Attributes))?
            .detach(),
    )
    .map_err(Error::boxed(Error::Attributes))?;

    for Write { path, id, .. } in &plan.writes {
        matches.reset();
        attributes
            .at_entry(path.as_bstr(), Some(EntryMode::FILE))
            .map_err(Error::boxed(Error::Attributes))?
            .matching_attributes(&mut matches);
        for found in matches.iter_selected() {
            if matches!(
                found.assignment.state,
                gix::attrs::StateRef::Set | gix::attrs::StateRef::Value(_)
            ) {
                return Err(Error::Unsupported(format!(
                    "the '{}' attribute of '{path}'",
                    found.assignment.name.as_str()
                )));
            }
        }

        let blob = repo.find_blob(*id).map_err(Error::boxed(Error::Objects))?;
        let converted = pipeline
            .convert_to_worktree(&blob.data, path.as_bstr(), Default::default())
            .map_err(Error::boxed(Error::Attributes))?;
        if !matches!(converted, ToWorktreeOutcome::Unchanged(_)) {
            return Err(Error::Unsupported(format!(
                "'{path}' would be converted when written to the worktree"
            )));
        }
    }
    Ok(())
}

/// Remove the files of removed paths, then the directories that became empty.
///
/// Failures are recorded in `outcome` and do not stop the checkout. Directories that cannot be
/// removed, because something remains in them or for another reason, are left.
fn remove_files(
    workdir: &Path,
    plan: &Plan,
    outcome: &mut Outcome,
    progress: &mut impl gix::Count,
) {
    let mut dirs = BTreeSet::new();
    for path in &plan.removals {
        let result = worktree_path(workdir, path.as_bstr())
            .map_err(|_| std::io::Error::other("path is not valid on this platform"))
            .and_then(std::fs::remove_file);
        match result {
            Ok(()) => outcome.files_removed += 1,
            Err(err) if is_absent(&err) => {}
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
        if let Ok(dir) = worktree_path(workdir, dir.as_bstr()) {
            std::fs::remove_dir(dir).ok();
        }
    }
}

/// Write the new and modified files, and return the metadata of the files written, and the
/// files that could not be written.
fn write_files(
    repo: &gix::Repository,
    workdir: &Path,
    plan: &Plan,
    progress: &mut impl gix::Count,
) -> (HashMap<BString, Stat>, Vec<PathError>) {
    let mut written = HashMap::new();
    let mut failed = Vec::new();
    for write in &plan.writes {
        match write_file(repo, workdir, write) {
            Ok(stat) => {
                written.insert(write.path.clone(), stat);
            }
            Err(error) => failed.push(PathError {
                path: write.path.clone(),
                error,
            }),
        }
        progress.inc();
    }
    (written, failed)
}

fn write_file(repo: &gix::Repository, workdir: &Path, write: &Write) -> std::io::Result<Stat> {
    use std::io::Write as _;

    let invalid = |_| std::io::Error::other("path is not valid on this platform");
    let file_path = worktree_path(workdir, write.path.as_bstr()).map_err(invalid)?;
    let blob = repo.find_blob(write.id).map_err(std::io::Error::other)?;
    // A file or symbolic link in the way is removed itself; symbolic links are not followed.
    // Several new paths may share it, so it may already have been replaced by the directory.
    if let Some(clear) = &write.clear {
        let clear = worktree_path(workdir, clear.as_bstr()).map_err(invalid)?;
        if !std::fs::symlink_metadata(&clear).is_ok_and(|metadata| metadata.is_dir()) {
            remove_if_present(&clear)?;
        }
    }
    // Like git, remove an existing file and create it again rather than writing into it.
    remove_if_present(&file_path)?;
    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file_path)?;
    file.write_all(&blob.data)?;
    drop(file);
    let metadata = gix::index::fs::Metadata::from_path_no_follow(&file_path)?;
    Stat::from_fs(&metadata).map_err(std::io::Error::other)
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if !is_absent(&err) => Err(err),
        _ => Ok(()),
    }
}

/// Write `result` as the new index into `lock`, with the metadata of the `written` files.
fn write_index(
    repo: &gix::Repository,
    lock: gix::lock::File,
    mut result: gix::index::State,
    written: &HashMap<BString, Stat>,
) -> Result<(), Error> {
    use std::io::Write;

    for (entry, path) in result.entries_mut_with_paths() {
        if let Some(stat) = written.get(path) {
            entry.stat = *stat;
        }
    }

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
    let lock = out
        .into_inner()
        .map_err(|err| Error::Index(err.into_error().into()))?;
    lock.commit()
        .map_err(|err| Error::Index(err.error.into()))?;
    Ok(())
}

fn worktree_path(workdir: &Path, path: &BStr) -> Result<PathBuf, Error> {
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
        .chain(plan.removals.iter().map(|path| path.as_bstr()));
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
fn is_absent(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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

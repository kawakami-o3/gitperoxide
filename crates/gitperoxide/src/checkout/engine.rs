//! The worktree update engine: moves the index and the worktree to a target index after checking
//! that nothing would be lost, and that the change is one gitperoxide supports.
//!
//! All checks run before the first change. The order of the changes follows git: files are
//! removed first, then directories that became empty, then files are written, and the index last.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use gix::Progress;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::index::entry::{Flags, Mode as EntryMode, Stat};

use super::{Error, Mode, Outcome, PathError};

/// What the current index must look like for the update to go ahead.
pub(crate) enum Rule {
    /// A two-way merge from `head`: the index must match `head`. Local changes are refused in
    /// either `mode`.
    TwoWayMerge { head: gix::index::State, mode: Mode },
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

    check_repository(repo)?;
    check_index(&index, "index")?;
    match &rule {
        Rule::TwoWayMerge { head, mode } => check_matches_head(&index, head, *mode)?,
    }
    check_index(&target, "target tree")?;

    // The same settings decide how gix-status looks at the worktree.
    let fs = repo
        .filesystem_options()
        .map_err(Error::boxed(Error::Status))?;
    let plan = Plan::new(&index, &target);
    check_paths(&index, &target, fs.ignore_case, fs.precompose_unicode)?;
    let refreshed = check_worktree(repo, &index, should_interrupt)?;
    check_blocked_paths(workdir, &plan, fs.ignore_case, fs.precompose_unicode)?;
    check_conversions(repo, &target, &plan)?;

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

    write_index(repo, lock, &index, target, &written, &refreshed)?;
    Ok(outcome)
}

/// The changes to make, as paths relative to the worktree root.
struct Plan {
    /// Paths of the current index that the target does not have.
    removals: Vec<BString>,
    /// Paths of the target that are new or have new content, with their blob, and whether the
    /// current index has them.
    writes: Vec<(BString, gix::ObjectId, bool)>,
}

impl Plan {
    fn new(index: &gix::index::State, target: &gix::index::State) -> Plan {
        let current: HashMap<&BStr, gix::ObjectId> = index
            .entries()
            .iter()
            .map(|entry| (entry.path(index), entry.id))
            .collect();
        let target_paths: HashSet<&BStr> = target
            .entries()
            .iter()
            .map(|entry| entry.path(target))
            .collect();
        let removals = index
            .entries()
            .iter()
            .map(|entry| entry.path(index))
            .filter(|path| !target_paths.contains(path))
            .map(ToOwned::to_owned)
            .collect();
        let writes = target
            .entries()
            .iter()
            .filter_map(|entry| {
                let path = entry.path(target);
                match current.get(path) {
                    Some(id) if *id == entry.id => None,
                    existing => Some((path.to_owned(), entry.id, existing.is_some())),
                }
            })
            .collect();
        Plan { removals, writes }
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

/// Refuse index states and entries the checkout does not handle. `what` names the index.
fn check_index(index: &gix::index::State, what: &str) -> Result<(), Error> {
    if index.is_sparse() {
        return Err(Error::Unsupported(format!("a sparse {what}")));
    }
    for entry in index.entries() {
        let path = entry.path(index);
        if entry.stage_raw() != 0 {
            return Err(Error::Unsupported(format!(
                "the unmerged path '{path}' in the {what}"
            )));
        }
        let refused = [
            (Flags::INTENT_TO_ADD, "is added with intent-to-add"),
            (Flags::ASSUME_VALID, "is marked assume-unchanged"),
            (Flags::SKIP_WORKTREE, "is marked skip-worktree"),
        ];
        for (flag, reason) in refused {
            if entry.flags.contains(flag) {
                return Err(Error::Unsupported(format!("'{path}' {reason}")));
            }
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

/// Refuse an index that differs from `head`, as it has staged changes.
fn check_matches_head(
    index: &gix::index::State,
    head: &gix::index::State,
    mode: Mode,
) -> Result<(), Error> {
    let entries = |state: &gix::index::State| -> BTreeSet<(BString, gix::ObjectId, u32)> {
        state
            .entries()
            .iter()
            .map(|entry| (entry.path(state).to_owned(), entry.id, entry.mode.bits()))
            .collect()
    };
    let (index_entries, head_entries) = (entries(index), entries(head));
    if let Some((path, _, _)) = index_entries.symmetric_difference(&head_entries).next() {
        return Err(Error::Unsupported(local_changes(path.as_bstr(), mode)));
    }
    Ok(())
}

fn local_changes(path: &BStr, mode: Mode) -> String {
    let action = match mode {
        Mode::Safe => "keeping",
        Mode::Force => "discarding",
    };
    format!("'{path}' has local changes; {action} local changes is not supported")
}

/// Refuse paths of `target` that change between a file and a directory, and paths of `target`
/// that the filesystem would treat as the same path.
fn check_paths(
    index: &gix::index::State,
    target: &gix::index::State,
    ignore_case: bool,
    precompose_unicode: bool,
) -> Result<(), Error> {
    let key = |path: &BStr| fs_key(path, ignore_case, precompose_unicode);

    // Every file and directory of the target by the name the filesystem would see.
    let mut names: HashMap<BString, (&BStr, bool)> = HashMap::new();
    for entry in target.entries() {
        let path = entry.path(target);
        for (name, is_dir) in path_and_parents(path) {
            match names.insert(key(name), (name, is_dir)) {
                Some((other, other_is_dir)) if other != name || other_is_dir != is_dir => {
                    return Err(Error::Unsupported(format!(
                        "the target tree has both '{other}' and '{name}', which are the same path in this worktree"
                    )));
                }
                _ => {}
            }
        }
    }

    // A file of the index where the target has a directory or the other way around, also when
    // they differ in case only.
    let mut index_files = HashSet::new();
    let mut index_dirs = HashSet::new();
    for entry in index.entries() {
        for (name, is_dir) in path_and_parents(entry.path(index)) {
            if is_dir {
                index_dirs.insert(key(name));
            } else {
                index_files.insert(key(name));
            }
        }
    }
    for (name_key, (name, is_dir)) in &names {
        let other_kind = if *is_dir { &index_files } else { &index_dirs };
        if other_kind.contains(name_key) {
            return Err(Error::Unsupported(format!(
                "'{name}' changes between a file and a directory"
            )));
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

/// Refuse local changes in the worktree. Return the current file metadata of entries whose
/// recorded metadata is outdated although their content is unchanged.
fn check_worktree(
    repo: &gix::Repository,
    index: &gix::index::State,
    should_interrupt: &AtomicBool,
) -> Result<HashMap<BString, Stat>, Error> {
    use gix::status::plumbing::index_as_worktree::{EntryStatus, traits::FastEq};
    use gix::status::plumbing::index_as_worktree_with_renames::{Entry, Recorder};

    let mut recorder = Recorder::default();
    repo.index_worktree_status(
        index,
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

    let mut refreshed = HashMap::new();
    for record in recorder.records {
        let Entry::Modification {
            rela_path, status, ..
        } = record
        else {
            continue;
        };
        match status {
            EntryStatus::NeedsUpdate(stat) => {
                refreshed.insert(rela_path.to_owned(), stat);
            }
            EntryStatus::Conflict { .. } | EntryStatus::Change(_) | EntryStatus::IntentToAdd => {
                return Err(Error::Unsupported(format!(
                    "'{rela_path}' was changed in the worktree; local changes are not supported"
                )));
            }
        }
    }
    Ok(refreshed)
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

/// Refuse new paths that something in the worktree occupies, or whose parent directories are
/// something else than directories.
///
/// With `ignore_case`, a new path may name the file of a removed path in the same directory that
/// differs only in case: that file is removed before the new one is written. A directory of the
/// new path must exist under the very same name, as git refuses to write into a directory whose
/// name differs in case when something untracked keeps it from being removed.
fn check_blocked_paths(
    workdir: &Path,
    plan: &Plan,
    ignore_case: bool,
    precompose_unicode: bool,
) -> Result<(), Error> {
    let mut checked_dirs = HashSet::new();
    let removed_by_key: HashMap<BString, &BStr> = if ignore_case {
        plan.removals
            .iter()
            .map(|path| (fs_key(path.as_bstr(), true, false), path.as_bstr()))
            .collect()
    } else {
        HashMap::new()
    };

    'paths: for (path, _, existing) in &plan.writes {
        if *existing {
            continue;
        }
        for (name, is_dir) in path_and_parents(path.as_bstr()) {
            if is_dir && !checked_dirs.insert(name) {
                continue;
            }
            let metadata = match std::fs::symlink_metadata(worktree_path(workdir, name)?) {
                Ok(metadata) => metadata,
                Err(err) if is_absent(&err) => continue 'paths,
                Err(err) => return Err(Error::Worktree(err)),
            };
            if is_dir {
                if metadata.is_dir() {
                    if ignore_case && !has_exact_name(workdir, name, precompose_unicode)? {
                        return Err(Error::Unsupported(format!(
                            "the directory '{name}' of '{path}' exists in the worktree in another case"
                        )));
                    }
                    continue;
                }
                return Err(Error::Unsupported(format!(
                    "'{name}' in the worktree is not a directory, but the target tree has '{path}'"
                )));
            }
            let renamed = removed_by_key
                .get(&fs_key(name, true, false))
                .map(|removed| same_file(workdir, removed, &metadata))
                .transpose()?
                .unwrap_or(false);
            if !renamed {
                return Err(Error::Unsupported(format!(
                    "'{name}' exists in the worktree but is not tracked"
                )));
            }
        }
    }
    Ok(())
}

/// Whether the parent directory of `name` has an entry of exactly that name, rather than one that
/// a filesystem ignoring case finds for it.
fn has_exact_name(workdir: &Path, name: &BStr, precompose_unicode: bool) -> Result<bool, Error> {
    let (parent, file_name) = match name.rfind_byte(b'/') {
        Some(end) => (name[..end].as_bstr(), name[end + 1..].as_bstr()),
        None => ("".into(), name),
    };
    let wanted = fs_key(file_name, false, precompose_unicode);
    for entry in std::fs::read_dir(worktree_path(workdir, parent)?).map_err(Error::Worktree)? {
        let entry = entry.map_err(Error::Worktree)?;
        let entry_name = gix::path::os_str_into_bstr(&entry.file_name())
            .map(|entry_name| fs_key(entry_name, false, precompose_unicode))
            .unwrap_or_default();
        if entry_name == wanted {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `metadata` is of the same regular file as the one at `path`.
fn same_file(workdir: &Path, path: &BStr, metadata: &std::fs::Metadata) -> Result<bool, Error> {
    let other = match std::fs::symlink_metadata(worktree_path(workdir, path)?) {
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
        Ok(metadata.dev() == other.dev() && metadata.ino() == other.ino())
    }
    #[cfg(not(unix))]
    {
        Ok(true)
    }
}

/// Refuse writes that would convert the content of a file.
///
/// Attributes come from the target tree, as git reads them from the index it checks out, and from
/// `.gitattributes` files in the worktree where the target tree has none, as git also reads those.
/// The worktree still has the `.gitattributes` files that the checkout removes, which git no
/// longer sees when it writes, so removing one is refused.
fn check_conversions(
    repo: &gix::Repository,
    target: &gix::index::State,
    plan: &Plan,
) -> Result<(), Error> {
    use gix::filter::plumbing::pipeline::convert::ToWorktreeOutcome;
    use gix::worktree::stack::state::attributes::Source;

    if plan.writes.is_empty() {
        return Ok(());
    }
    // A filesystem that ignores case reads a tracked `.GITATTRIBUTES` as `.gitattributes`, so
    // the worktree may give its content before the checkout; such names are refused, whatever
    // `core.ignoreCase` says.
    let file_name = |path: &BStr| path.rsplit_str("/").next().unwrap_or_default().to_owned();
    if let Some(path) = target
        .entries()
        .iter()
        .map(|entry| entry.path(target))
        .chain(plan.removals.iter().map(|path| path.as_bstr()))
        .find(|path| {
            let name = file_name(path);
            name != b".gitattributes".as_slice() && may_be_gitattributes(name.as_bstr())
        })
    {
        return Err(Error::Unsupported(format!(
            "'{path}', which a filesystem may store as .gitattributes"
        )));
    }
    // For the same reason, a written file must not be in a directory that a filesystem may store
    // as one that holds a tracked `.gitattributes` under another name, whatever `core.ignoreCase`
    // and `core.precomposeUnicode` say. Names with characters other than ASCII are assumed to
    // match, as filesystems fold their case and composition in different ways.
    let attribute_dirs: Vec<&BStr> = target
        .entries()
        .iter()
        .map(|entry| entry.path(target))
        .chain(plan.removals.iter().map(|path| path.as_bstr()))
        .filter(|path| file_name(path) == b".gitattributes".as_slice())
        .map(|path| path[..path.len() - b".gitattributes".len()].as_bstr())
        .map(|dir| dir.strip_suffix(b"/").unwrap_or(dir).as_bstr())
        .collect();
    for (path, _, _) in &plan.writes {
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
        .attributes_only(target, Source::IdMappingThenWorktree)
        .map_err(Error::boxed(Error::Attributes))?;
    let mut matches =
        attributes.selected_attribute_matches(["filter", "ident", "working-tree-encoding"]);
    let mut pipeline = gix::filter::Pipeline::new(
        repo,
        repo.attributes_only(target, Source::IdMappingThenWorktree)
            .map_err(Error::boxed(Error::Attributes))?
            .detach(),
    )
    .map_err(Error::boxed(Error::Attributes))?;

    for (path, id, _) in &plan.writes {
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

/// Remove the files the target does not have, then the directories that became empty.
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
    for (path, id, existing) in &plan.writes {
        match write_file(repo, workdir, path.as_bstr(), *id, *existing) {
            Ok(stat) => {
                written.insert(path.clone(), stat);
            }
            Err(error) => failed.push(PathError {
                path: path.clone(),
                error,
            }),
        }
        progress.inc();
    }
    (written, failed)
}

fn write_file(
    repo: &gix::Repository,
    workdir: &Path,
    path: &BStr,
    id: gix::ObjectId,
    existing: bool,
) -> std::io::Result<Stat> {
    use std::io::Write;

    let file_path = worktree_path(workdir, path)
        .map_err(|_| std::io::Error::other("path is not valid on this platform"))?;
    let blob = repo.find_blob(id).map_err(std::io::Error::other)?;
    if existing {
        // Like git, remove the file and create it again rather than writing into it.
        std::fs::remove_file(&file_path)?;
    } else if let Some(parent) = file_path.parent() {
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

/// Write `target` as the new index into `lock`.
///
/// Entries of files that were not written keep the metadata of the current index (or the
/// `refreshed` metadata, if the worktree comparison found it outdated); written files get the
/// metadata read after writing them.
fn write_index(
    repo: &gix::Repository,
    lock: gix::lock::File,
    index: &gix::index::State,
    mut target: gix::index::State,
    written: &HashMap<BString, Stat>,
    refreshed: &HashMap<BString, Stat>,
) -> Result<(), Error> {
    use std::io::Write;

    for (entry, path) in target.entries_mut_with_paths() {
        if let Some(stat) = written.get(path) {
            entry.stat = *stat;
        } else if let Some(current) = index.entry_by_path(path) {
            entry.stat = refreshed.get(path).copied().unwrap_or(current.stat);
        }
    }

    let config = repo.config_snapshot();
    let skip_hash = config
        .boolean("index.skipHash")
        .or_else(|| config.boolean("feature.manyFiles"))
        .unwrap_or(false);
    let file = gix::index::File::from_state(target, repo.index_path());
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

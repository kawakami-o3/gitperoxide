//! `push.recurseSubmodules` and `submodule.recurse`: git's check that the commits of submodules
//! that a push refers to are on a remote (`find_unpushed_submodules()` in submodule.c), done in
//! process where git runs `git rev-list` in each submodule.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::objs::tree::EntryKind;

use super::Error;
use super::gitmodules::{Gitmodules, Source};
use crate::git_config::{entries, git_bool};

/// What git does with the submodules of a push.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Mode {
    #[default]
    Off,
    /// Refuse the push if a submodule has commits that no remote has.
    Check,
    /// Push such submodules first, then check.
    OnDemand,
    /// Push only the submodules.
    Only,
}

/// `push.recurseSubmodules` and `submodule.recurse`, which git reads into one setting: the last
/// value of either counts. A value on which git fails is an error, also one that a later value
/// overrides.
pub(super) fn mode(config: &gix::config::File) -> Result<Mode, String> {
    let mut mode = Mode::Off;
    for section in config.sections() {
        let header = section.header();
        if header.subsection_name().is_some() {
            continue;
        }
        let key = if header.name().eq_ignore_ascii_case(b"push") {
            "recursesubmodules"
        } else if header.name().eq_ignore_ascii_case(b"submodule") {
            "recurse"
        } else {
            continue;
        };
        if !section.contains_value_name(key) {
            continue;
        }
        for entry in entries(&section)?
            .into_iter()
            .filter(|entry| entry.key == key)
        {
            let value = entry.value.as_ref().map(|value| value.as_bstr());
            mode = if key == "recurse" {
                match git_bool(value) {
                    Some(true) => Mode::OnDemand,
                    Some(false) => Mode::Off,
                    None => return Err("a value of submodule.recurse that is not a boolean".into()),
                }
            } else {
                match (git_bool(value), value.map(|value| value.as_bytes())) {
                    (Some(false), _) => Mode::Off,
                    (None, Some(b"check")) => Mode::Check,
                    (None, Some(b"on-demand")) => Mode::OnDemand,
                    (None, Some(b"only")) => Mode::Only,
                    _ => {
                        return Err(
                            "a value of push.recurseSubmodules that git does not read".into()
                        );
                    }
                }
            };
        }
    }
    Ok(mode)
}

fn fail(message: impl Into<String>) -> Error {
    Error::SubmoduleCheck(message.into().into())
}

fn failed<E: std::error::Error + Send + Sync + 'static>(err: E) -> Error {
    Error::SubmoduleCheck(Box::new(err))
}

/// The paths of the submodules that have commits no remote has, in the order of their bytes: those
/// that the commits of `new_values` change, which the remote-tracking refs of `remote` (a name, or
/// a URL as given) do not reach.
///
/// `repo` must have a worktree.
pub(super) fn unpushed(
    repo: &gix::Repository,
    remote: &BStr,
    new_values: impl IntoIterator<Item = gix::ObjectId>,
    should_interrupt: &AtomicBool,
) -> Result<Vec<BString>, Error> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| fail("a repository without a worktree"))?
        .to_owned();
    let mut tips = Vec::new();
    for id in new_values {
        if let Some(commit) = peel_to_commit(repo, id)?
            && !tips.contains(&commit)
        {
            tips.push(commit);
        }
    }
    if tips.is_empty() {
        return Ok(Vec::new());
    }
    let graft_file = std::env::var_os("GIT_GRAFT_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.common_dir().join("info").join("grafts"));
    check_grafts(&graft_file, repo.object_hash())?;

    let pattern = remotes_pattern(remote);
    let mut hidden = Vec::new();
    for reference in repo
        .references()
        .map_err(failed)?
        .prefixed(b"refs/remotes/".as_bstr())
        .map_err(failed)?
    {
        let reference = reference.map_err(|err| fail(err.to_string()))?;
        let name = reference.name().as_bstr().to_owned();
        if !gix::glob::wildmatch(
            pattern.as_bstr(),
            name.as_bstr(),
            gix::glob::wildmatch::Mode::empty(),
        ) {
            continue;
        }
        match peel_reference(repo, reference, 1)? {
            Peeled::Commit(id) => hidden.push(id),
            Peeled::Other | Peeled::BrokenTag | Peeled::Dangling => {}
            Peeled::Missing => {
                return Err(fail(format!(
                    "the ref {name}, which leads to an object that does not exist"
                )));
            }
        }
    }

    let changed = changed_gitlinks(repo, tips, hidden, should_interrupt)?;
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    // git reads the worktree's file when it looks at the first gitlink, whatever follows.
    let worktree_modules = worktree_gitmodules(repo, &workdir)?;
    let mut by_name: BTreeMap<BString, Vec<gix::ObjectId>> = BTreeMap::new();
    // The `.gitmodules` of commits, by the blob, as git keeps them.
    let mut blobs: HashMap<Option<gix::ObjectId>, Gitmodules> = HashMap::new();
    for change in changed {
        let blob = commit_gitmodules(repo, change.commit)?;
        let modules = match blobs.entry(blob) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                // git reads no submodules from a blob it does not have, or an object that is not
                // a blob.
                let modules = match blob {
                    Some(id) => match repo.try_find_object(id).map_err(failed)? {
                        Some(object) if object.kind == gix::object::Kind::Blob => {
                            Gitmodules::read(&object.data, Source::Commit).map_err(fail)?
                        }
                        Some(_) => Gitmodules::default(),
                        None if has_promisor(repo)? => {
                            return Err(fail(format!(
                                "the .gitmodules blob {id}, which git fetches from a promisor \
                                 remote"
                            )));
                        }
                        None => Gitmodules::default(),
                    },
                    None => Gitmodules::default(),
                };
                entry.insert(modules)
            }
        };
        let name = match modules.name_of(change.path.as_bstr()) {
            Some(name) => name.to_owned(),
            None if is_populated(&workdir, change.path.as_bstr()) => {
                if modules.has(change.path.as_bstr()) {
                    // git warns that the gitlink collides with a submodule of that name.
                    continue;
                }
                change.path
            }
            None => continue,
        };
        let ids = by_name.entry(name).or_default();
        if !ids.contains(&change.id) {
            ids.push(change.id);
        }
    }

    let mut paths = Vec::new();
    for (name, ids) in by_name {
        let path = match worktree_modules.path_of(name.as_bstr()) {
            Some(Some(path)) => path.to_owned(),
            Some(None) => continue,
            // An absolute name stops the check below, as an absolute path does.
            None if is_absolute(name.as_bstr()) || is_populated(&workdir, name.as_bstr()) => name,
            None => continue,
        };
        if should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        if needs_pushing(repo, &workdir, path.as_bstr(), &ids, should_interrupt)? {
            paths.push(path);
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// The pattern of `--remotes=<remote>`: `refs/remotes/<remote>`, with `/*` unless it has glob
/// characters of its own.
fn remotes_pattern(remote: &BStr) -> BString {
    let mut pattern = BString::from("refs/remotes/");
    pattern.extend_from_slice(remote);
    if !remote.iter().any(|byte| matches!(byte, b'?' | b'*' | b'[')) {
        if !pattern.ends_with(b"/") {
            pattern.push(b'/');
        }
        pattern.push(b'*');
    }
    pattern
}

/// Where a ref, or an object, leads.
enum Peeled {
    Commit(gix::ObjectId),
    /// An object that is not a commit, nor a tag that leads to one.
    Other,
    /// A tag whose target, or that of a tag it leads to, does not exist. git's revision walk
    /// drops it among the commits to leave out, and fails on it among those to walk.
    BrokenTag,
    /// A symbolic ref to a ref that does not exist, or a chain of more symbolic refs than git
    /// follows, which git passes over.
    Dangling,
    /// The object of the ref does not exist, on which git fails.
    Missing,
}

/// How many refs git reads to resolve one (`SYMREF_MAXDEPTH`).
const SYMREF_MAX_DEPTH: usize = 5;

/// Where `reference` leads, when it is the `depth`th ref read on the way, counting from 1.
fn peel_reference<'repo>(
    repo: &'repo gix::Repository,
    mut reference: gix::Reference<'repo>,
    depth: usize,
) -> Result<Peeled, Error> {
    for _ in depth..=SYMREF_MAX_DEPTH {
        let target = match reference.target() {
            gix::refs::TargetRef::Object(id) => id.to_owned(),
            gix::refs::TargetRef::Symbolic(name) => {
                match repo.try_find_reference(name).map_err(failed)? {
                    Some(next) => {
                        reference = next;
                        continue;
                    }
                    None => return Ok(Peeled::Dangling),
                }
            }
        };
        return peel_id(repo, target);
    }
    Ok(Peeled::Dangling)
}

/// Where the object `id` leads through tags.
fn peel_id(repo: &gix::Repository, mut id: gix::ObjectId) -> Result<Peeled, Error> {
    let mut seen = Vec::new();
    loop {
        let Some(object) = repo.try_find_object(id).map_err(failed)? else {
            return Ok(if seen.is_empty() {
                Peeled::Missing
            } else {
                Peeled::BrokenTag
            });
        };
        match object.kind {
            gix::object::Kind::Commit => return Ok(Peeled::Commit(id)),
            gix::object::Kind::Tag => {
                if seen.contains(&id) {
                    return Err(fail(format!("tag {id} refers to itself")));
                }
                seen.push(id);
                id = object.into_tag().target_id().map_err(failed)?.detach();
            }
            _ => return Ok(Peeled::Other),
        }
    }
}

/// The commit a new value leads to, if any. git fails on a missing object.
fn peel_to_commit(
    repo: &gix::Repository,
    id: gix::ObjectId,
) -> Result<Option<gix::ObjectId>, Error> {
    match peel_id(repo, id)? {
        Peeled::Commit(commit) => Ok(Some(commit)),
        Peeled::Other | Peeled::Dangling => Ok(None),
        Peeled::BrokenTag | Peeled::Missing => Err(fail(format!(
            "object {id} leads to an object that does not exist"
        ))),
    }
}

/// Fail if the file at `path` has a graft that git applies, which gix does not.
fn check_grafts(path: &Path, hash: gix::hash::Kind) -> Result<(), Error> {
    let content = match std::fs::read(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(failed(err)),
    };
    if content.lines().any(|line| is_graft(line, hash)) {
        return Err(fail(
            "grafts (info/grafts or GIT_GRAFT_FILE), which git applies to history and gix does \
             not",
        ));
    }
    Ok(())
}

/// git's `isspace()`.
fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// Whether git's `read_graft_line()` takes `line` for a graft: an object id and the ids of its
/// parents, each after one whitespace character.
fn is_graft(line: &[u8], hash: gix::hash::Kind) -> bool {
    let line = line.trim_end_with(|c| c.is_ascii() && is_space(c as u8));
    if line.is_empty() || line.starts_with(b"#") {
        return false;
    }
    let len = hash.len_in_hex();
    let is_id = |hex: &[u8]| hex.len() == len && hex.iter().all(u8::is_ascii_hexdigit);
    line.len() >= len
        && is_id(&line[..len])
        && (line.len() - len).is_multiple_of(len + 1)
        && line[len..]
            .chunks(len + 1)
            .all(|chunk| is_space(chunk[0]) && is_id(&chunk[1..]))
}

/// A gitlink that a commit changed.
struct Change {
    commit: gix::ObjectId,
    path: BString,
    id: gix::ObjectId,
}

/// The gitlinks that the commits reachable from `tips` and not from `hidden` change, as git's
/// combined diff finds them: against the only parent, or for a merge, those that differ from every
/// parent. Commits without parents change nothing.
fn changed_gitlinks(
    repo: &gix::Repository,
    tips: Vec<gix::ObjectId>,
    hidden: Vec<gix::ObjectId>,
    should_interrupt: &AtomicBool,
) -> Result<Vec<Change>, Error> {
    let mut changes = Vec::new();
    let mut state = gix::diff::tree::State::default();
    let walk = repo
        .rev_walk(tips)
        .with_hidden(hidden)
        .all()
        .map_err(failed)?;
    for info in walk {
        if should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        let info = info.map_err(failed)?;
        let Some((first, others)) = info.parent_ids.split_first() else {
            continue;
        };
        let tree = commit_tree(repo, info.id)?;
        let first_tree = commit_tree(repo, *first)?;
        let mut recorder = gix::diff::tree::Recorder::default();
        {
            let new = repo.find_object(tree).map_err(failed)?;
            let old = repo.find_object(first_tree).map_err(failed)?;
            gix::diff::tree(
                gix::objs::TreeRefIter::from_bytes(&old.data, repo.object_hash()),
                gix::objs::TreeRefIter::from_bytes(&new.data, repo.object_hash()),
                &mut state,
                &repo.objects,
                &mut recorder,
            )
            .map_err(failed)?;
        }
        let other_trees = others
            .iter()
            .map(|id| commit_tree(repo, *id))
            .collect::<Result<Vec<_>, _>>()?;
        for change in recorder.records {
            use gix::diff::tree::recorder::Change as Recorded;
            let (mode, id, path) = match change {
                Recorded::Addition {
                    entry_mode,
                    oid,
                    path,
                    ..
                }
                | Recorded::Modification {
                    entry_mode,
                    oid,
                    path,
                    ..
                } => (entry_mode, oid, path),
                Recorded::Deletion { .. } => continue,
            };
            if mode.kind() != EntryKind::Commit {
                continue;
            }
            let mut differs = true;
            for other in &other_trees {
                if let Some((other_mode, other_id)) = entry_at(repo, *other, path.as_bstr())?
                    && other_mode == mode
                    && other_id == id
                {
                    differs = false;
                    break;
                }
            }
            if differs {
                changes.push(Change {
                    commit: info.id,
                    path,
                    id,
                });
            }
        }
    }
    Ok(changes)
}

fn commit_tree(repo: &gix::Repository, id: gix::ObjectId) -> Result<gix::ObjectId, Error> {
    repo.find_commit(id)
        .map_err(failed)?
        .tree_id()
        .map(|id| id.detach())
        .map_err(failed)
}

/// The mode and id of the entry at `path` in `tree`.
fn entry_at(
    repo: &gix::Repository,
    tree: gix::ObjectId,
    path: &BStr,
) -> Result<Option<(gix::objs::tree::EntryMode, gix::ObjectId)>, Error> {
    let tree = repo.find_tree(tree).map_err(failed)?;
    let entry = tree
        .lookup_entry(path.split(|&byte| byte == b'/').map(BString::from))
        .map_err(failed)?;
    Ok(entry.map(|entry| (entry.mode(), entry.object_id())))
}

/// The blob of the `.gitmodules` of `commit`'s tree, if it has one.
fn commit_gitmodules(
    repo: &gix::Repository,
    commit: gix::ObjectId,
) -> Result<Option<gix::ObjectId>, Error> {
    let tree = commit_tree(repo, commit)?;
    Ok(entry_at(repo, tree, b".gitmodules".as_bstr())?
        .filter(|(mode, _)| !mode.is_tree() && !mode.is_commit())
        .map(|(_, id)| id))
}

/// The submodules of the worktree's `.gitmodules`: the file, or if there is none, the one in the
/// index, or the one of `HEAD`. None while the file has a conflict in the index.
fn worktree_gitmodules(repo: &gix::Repository, workdir: &Path) -> Result<Gitmodules, Error> {
    let index = repo.index_or_empty().map_err(failed)?;
    let name = b".gitmodules".as_bstr();
    if index
        .entry_range(name)
        .is_some_and(|range| index.entries()[range].iter().any(|e| e.stage_raw() != 0))
    {
        return Ok(Gitmodules::default());
    }
    let file = workdir.join(".gitmodules");
    // git looks for the file with `lstat()`, and reads nothing from one it cannot read, such as
    // a directory or a symbolic link that leads nowhere.
    if std::fs::symlink_metadata(&file).is_ok() {
        return match std::fs::read(&file) {
            Ok(content) => Gitmodules::read(&content, Source::WorktreeFile).map_err(fail),
            Err(_) => Ok(Gitmodules::default()),
        };
    }
    let staged = index
        .entry_by_path_and_stage(name, gix::index::entry::Stage::Unconflicted)
        .map(|entry| entry.id);
    let blob = match staged {
        Some(id) => Some(id),
        None => match repo.head_tree_id_or_empty() {
            Ok(tree) if !tree.is_empty_tree() => entry_at(repo, tree.detach(), name)?
                .filter(|(mode, _)| !mode.is_tree() && !mode.is_commit())
                .map(|(_, id)| id),
            _ => None,
        },
    };
    let Some(id) = blob else {
        return Ok(Gitmodules::default());
    };
    match repo.try_find_object(id).map_err(failed)? {
        Some(object) if object.kind == gix::object::Kind::Blob => {
            Gitmodules::read(&object.data, Source::WorktreeBlob).map_err(fail)
        }
        _ => Ok(Gitmodules::default()),
    }
}

/// Whether `<path>/.git` in the worktree leads to a git directory
/// (`is_submodule_populated_gently()`).
fn is_populated(workdir: &Path, path: &BStr) -> bool {
    git_dir_of(workdir, path).is_some()
}

/// Whether `path` is absolute, as git takes it on this platform.
fn is_absolute(path: &BStr) -> bool {
    path.first() == Some(&b'/')
        || (cfg!(windows) && path.first() == Some(&b'\\'))
        || gix::path::from_byte_slice(path).is_ok_and(Path::is_absolute)
}

/// `<workdir>/<path>`, put together as git does it.
fn in_worktree(workdir: &Path, path: &BStr) -> Option<PathBuf> {
    let mut joined = workdir.as_os_str().to_owned();
    joined.push("/");
    joined.push(gix::path::from_byte_slice(path).ok()?);
    Some(PathBuf::from(joined))
}

/// The git directory `<path>/.git` leads to, if it leads to one.
fn git_dir_of(workdir: &Path, path: &BStr) -> Option<PathBuf> {
    let dot_git = in_worktree(workdir, path)?.join(".git");
    let git_dir = if dot_git.is_file() {
        gix::discover::path::from_gitdir_file(&dot_git).ok()?
    } else {
        dot_git
    };
    gix::discover::is_git(&git_dir).ok().map(|_| git_dir)
}

/// git's `validate_submodule_path()`: no component of `path` in the worktree is a symbolic link.
fn check_no_symbolic_links(workdir: &Path, path: &BStr) -> Result<(), Error> {
    let is_separator = |byte: u8| byte == b'/' || (cfg!(windows) && byte == b'\\');
    let ends = path
        .iter()
        .enumerate()
        .filter(|(_, byte)| is_separator(**byte))
        .map(|(index, _)| index)
        .chain(std::iter::once(path.len()));
    for end in ends.filter(|&end| end > 0) {
        let Some(prefix) = in_worktree(workdir, path[..end].as_bstr()) else {
            continue;
        };
        if std::fs::symlink_metadata(prefix).is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            return Err(fail(format!(
                "a symbolic link in the path of the submodule {}",
                path[..end].as_bstr()
            )));
        }
    }
    Ok(())
}

/// Open the submodule whose git directory is `git_dir` as git's `rev-list` in it sees it: with
/// the environment that git does not pass to it left out, and whoever owns it.
fn open_submodule(
    superproject: &gix::Repository,
    git_dir: PathBuf,
) -> Result<gix::Repository, Error> {
    let mut options = superproject
        .open_options()
        .clone_without_trust()
        .with_enforced_trust(gix::sec::Trust::Full);
    options.permissions.env.objects = gix::sec::Permission::Deny;
    let repo = options.open(git_dir).map_err(failed)?;
    let snapshot = repo.config_snapshot();
    crate::connection::check_repository(&repo, snapshot.plumbing())
        .map_err(|err| fail(Error::from(err).to_string()))?;
    Ok(repo)
}

/// Whether the submodule at `path` has commits of `ids` that no remote has
/// (`submodule_needs_pushing()`).
/// Where git cannot tell, as for a submodule that is not checked out, it does not.
fn needs_pushing(
    superproject: &gix::Repository,
    workdir: &Path,
    path: &BStr,
    ids: &[gix::ObjectId],
    should_interrupt: &AtomicBool,
) -> Result<bool, Error> {
    if is_absolute(path) {
        return Err(fail(format!(
            "the absolute path {path} of a submodule, which git looks for both below the \
             worktree and as it is"
        )));
    }
    check_no_symbolic_links(workdir, path)?;
    let Some(git_dir) = git_dir_of(workdir, path) else {
        return Ok(false);
    };
    let repo = open_submodule(superproject, git_dir)?;
    check_grafts(
        &repo.common_dir().join("info").join("grafts"),
        repo.object_hash(),
    )?;

    let mut missing = false;
    for id in ids {
        match repo.try_find_header(*id).map_err(failed)? {
            None => missing = true,
            Some(header) if header.kind() == gix::object::Kind::Commit => {}
            Some(header) => {
                return Err(fail(format!(
                    "the gitlink of the submodule {path} is a {}, not a commit",
                    header.kind()
                )));
            }
        }
    }
    if missing {
        if has_promisor(&repo)? {
            return Err(fail(format!(
                "an object that the submodule {path} lacks, which git fetches from its promisor \
                 remote"
            )));
        }
        return Ok(false);
    }

    let Some(all) = tips(&repo, None)? else {
        return Ok(false);
    };
    if reaches_beyond(&repo, ids, all, should_interrupt)? {
        return Ok(false);
    }
    let Some(remotes) = tips(&repo, Some(b"refs/remotes/".as_bstr()))? else {
        return Ok(false);
    };
    if remotes.count == 0 {
        return Ok(false);
    }
    reaches_beyond(&repo, ids, remotes, should_interrupt)
}

/// The commits of refs.
struct Tips {
    ids: Vec<gix::ObjectId>,
    /// How many refs there are that lead to an object.
    count: usize,
}

/// The commits of the refs below `prefix`, or of all refs and the `HEAD` of each worktree (git's
/// `--all`). `None` if a ref leads to an object that does not exist, on which git's `rev-list`
/// fails.
fn tips(repo: &gix::Repository, prefix: Option<&BStr>) -> Result<Option<Tips>, Error> {
    let platform = repo.references().map_err(failed)?;
    let references = match prefix {
        Some(prefix) => platform.prefixed(prefix).map_err(failed)?,
        None => platform.all().map_err(failed)?,
    };
    let mut tips = Tips {
        ids: Vec::new(),
        count: 0,
    };
    // A dangling symbolic ref is passed over, as git's iteration of refs passes over it.
    let mut add = |peeled: Peeled| match peeled {
        Peeled::Commit(id) => {
            tips.ids.push(id);
            tips.count += 1;
            true
        }
        Peeled::Other | Peeled::BrokenTag => {
            tips.count += 1;
            true
        }
        Peeled::Dangling => true,
        Peeled::Missing => false,
    };
    for reference in references {
        let reference = reference.map_err(|err| fail(err.to_string()))?;
        if !add(peel_reference(repo, reference, 1)?) {
            return Ok(None);
        }
    }
    if prefix.is_none() {
        // The `HEAD` of this worktree, of the main one, and of each linked one, read from the
        // refs of this repository as git reads them (`other_head_refs()`), passing over those
        // that do not exist.
        // git lists a linked worktree only if its `gitdir` file has content
        // (`get_linked_worktree()`), and passes over a `HEAD` it cannot read.
        let mut others = vec![BString::from("main-worktree/HEAD")];
        for worktree in repo.worktrees().map_err(failed)? {
            let has_gitdir = std::fs::read(worktree.git_dir().join("gitdir"))
                .is_ok_and(|content| !content.is_empty());
            let Ok(id) = worktree.id() else {
                continue;
            };
            if has_gitdir {
                let mut name = BString::from("worktrees/");
                name.extend_from_slice(id);
                name.extend_from_slice(b"/HEAD");
                others.push(name);
            }
        }
        if let Some(reference) = repo.try_find_reference("HEAD").map_err(failed)?
            && !add(peel_reference(repo, reference, 1)?)
        {
            return Ok(None);
        }
        for name in others {
            let Ok(Some(reference)) = repo.try_find_reference(name.as_bstr()) else {
                continue;
            };
            if !add(peel_reference(repo, reference, 1)?) {
                return Ok(None);
            }
        }
    }
    Ok(Some(tips))
}

/// Whether a commit of `ids` is not reachable from `tips`.
fn reaches_beyond(
    repo: &gix::Repository,
    ids: &[gix::ObjectId],
    tips: Tips,
    should_interrupt: &AtomicBool,
) -> Result<bool, Error> {
    let mut walk = repo
        .rev_walk(ids.iter().copied())
        .with_hidden(tips.ids)
        .all()
        .map_err(failed)?;
    if should_interrupt.load(Ordering::Relaxed) {
        return Err(Error::Interrupted);
    }
    match walk.next() {
        Some(Ok(_)) => Ok(true),
        Some(Err(err)) => Err(failed(err)),
        None => Ok(false),
    }
}

/// Whether git would fetch objects that `repo` lacks: it has `extensions.partialClone` or a remote
/// with `promisor` set.
fn has_promisor(repo: &gix::Repository) -> Result<bool, Error> {
    let snapshot = repo.config_snapshot();
    let config = snapshot.plumbing();
    if config.string("extensions.partialClone").is_some() {
        return Ok(true);
    }
    for section in config.sections_by_name("remote").into_iter().flatten() {
        if section.header().subsection_name().is_none() {
            continue;
        }
        for entry in entries(&section).map_err(fail)? {
            if entry.key == "promisor"
                && git_bool(entry.value.as_ref().map(|value| value.as_bstr())) == Some(true)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode_of(config: &str) -> Result<Mode, String> {
        mode(
            &gix::config::File::from_bytes_no_includes(
                config.as_bytes(),
                gix::config::file::Metadata::api(),
                Default::default(),
            )
            .unwrap(),
        )
    }

    #[test]
    fn settings_are_read_as_git_reads_them() {
        for (config, expected) in [
            ("[push]\n\trecurseSubmodules = check\n", Ok(Mode::Check)),
            (
                "[push]\n\trecurseSubmodules = on-demand\n",
                Ok(Mode::OnDemand),
            ),
            ("[push]\n\trecurseSubmodules = only\n", Ok(Mode::Only)),
            ("[push]\n\trecurseSubmodules = no\n", Ok(Mode::Off)),
            ("[push]\n\trecurseSubmodules = \n", Ok(Mode::Off)),
            ("[push]\n\trecurseSubmodules = 0\n", Ok(Mode::Off)),
            ("[push]\n\trecurseSubmodules = Check\n", Err(())),
            ("[push]\n\trecurseSubmodules = true\n", Err(())),
            ("[push]\n\trecurseSubmodules\n", Err(())),
            ("[push]\n\trecurseSubmodules = bogus\n", Err(())),
            ("[submodule]\n\trecurse\n", Ok(Mode::OnDemand)),
            ("[submodule]\n\trecurse = yes\n", Ok(Mode::OnDemand)),
            ("[submodule]\n\trecurse = off\n", Ok(Mode::Off)),
            ("[submodule]\n\trecurse = bogus\n", Err(())),
            ("[submodule \"x\"]\n\trecurse = bogus\n", Ok(Mode::Off)),
            ("[push \"x\"]\n\trecurseSubmodules = bogus\n", Ok(Mode::Off)),
            (
                "[submodule]\n\trecurse = true\n[push]\n\trecurseSubmodules = check\n",
                Ok(Mode::Check),
            ),
            (
                "[push]\n\trecurseSubmodules = check\n[submodule]\n\trecurse = false\n",
                Ok(Mode::Off),
            ),
            (
                "[push]\n\trecurseSubmodules = bogus\n\trecurseSubmodules = check\n",
                Err(()),
            ),
        ] {
            assert_eq!(mode_of(config).map_err(|_| ()), expected, "{config}");
        }
    }

    #[test]
    fn remotes_are_matched_as_git_matches_them() {
        let matches = |remote: &str, name: &str| {
            gix::glob::wildmatch(
                remotes_pattern(remote.into()).as_bstr(),
                name.into(),
                gix::glob::wildmatch::Mode::empty(),
            )
        };
        assert!(matches("origin", "refs/remotes/origin/main"));
        assert!(matches("origin", "refs/remotes/origin/a/b"));
        assert!(!matches("origin", "refs/remotes/origin2/main"));
        assert!(!matches("origin", "refs/remotes/origin"));
        assert!(matches("a/b", "refs/remotes/a/b/main"));
        assert!(matches("o*", "refs/remotes/other/main"));
        assert!(!matches(
            "https://example.com/r.git",
            "refs/remotes/https/main"
        ));
    }

    #[test]
    fn grafts_are_lines_git_reads() {
        let id = "1".repeat(40);
        let parent = "2".repeat(40);
        let sha1 = gix::hash::Kind::Sha1;
        assert!(is_graft(id.as_bytes(), sha1));
        assert!(is_graft(format!("{id} {parent}  \r").as_bytes(), sha1));
        assert!(is_graft(format!("{id}\t{parent}").as_bytes(), sha1));
        assert!(is_graft("A".repeat(40).as_bytes(), sha1));
        assert!(!is_graft("1".repeat(64).as_bytes(), sha1));
        assert!(!is_graft(b"   ", sha1));
        assert!(!is_graft(format!("#{id}").as_bytes(), sha1));
        assert!(!is_graft(format!("{id}  {parent}").as_bytes(), sha1));
        assert!(!is_graft(
            format!("{id} {}", "2".repeat(39)).as_bytes(),
            sha1
        ));
        assert!(!is_graft(b"not a graft", sha1));
    }
}

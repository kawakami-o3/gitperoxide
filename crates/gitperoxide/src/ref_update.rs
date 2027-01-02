//! Parts of updating refs that pushes and fetches share.

use std::collections::{BTreeMap, BTreeSet};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::lock::acquire::Fail;
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
use gix::refs::{FullName, Target};

use crate::reflog;
use crate::shallow::{Boundary, Cut};

pub(crate) type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// The most refs read to resolve one ref, the first one included, as git's `SYMREF_MAXDEPTH`: a
/// chain of five symbolic refs cannot be resolved.
pub(crate) const MAX_REFS_READ: usize = 5;

/// A ref and the chain of symbolic refs leading from it to the ref holding a value.
pub(crate) struct Resolved {
    /// The ref.
    pub(crate) name: gix::refs::FullName,
    /// Each symbolic ref on the way, with the name it points to.
    pub(crate) symbolic: Vec<(gix::refs::FullName, gix::refs::FullName)>,
    /// The ref at the end of the chain, which may not exist.
    pub(crate) final_name: gix::refs::FullName,
    /// The value of the final ref, if it exists.
    pub(crate) value: Option<gix::ObjectId>,
}

/// Follow the ref `name` to the ref holding its value.
///
/// Like git, a symbolic ref is followed however long the chain is.
pub(crate) fn resolve(repo: &gix::Repository, name: &BStr) -> Result<Resolved, BoxError> {
    let name: gix::refs::FullName = name.try_into()?;

    let mut symbolic = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut current = name.clone();
    let value = loop {
        if !seen.insert(current.clone()) {
            return Err(format!("symbolic refs from '{}' form a cycle", name.as_bstr()).into());
        }
        let Some(existing) = repo.try_find_reference(current.as_ref())? else {
            break None;
        };
        match existing.target() {
            gix::refs::TargetRef::Object(id) => break Some(id.to_owned()),
            gix::refs::TargetRef::Symbolic(next) => {
                let next = next.to_owned();
                symbolic.push((current, next.clone()));
                current = next;
            }
        }
    };
    Ok(Resolved {
        name,
        symbolic,
        final_name: current,
        value,
    })
}

/// Fail if creating `name` would conflict with an existing ref that is a directory of it or has it
/// as a directory (`a` and `a/b`), as git refuses.
///
/// Both loose refs and packed refs are checked. A gix 0.92 ref transaction detects such a conflict
/// with loose refs only, and would otherwise create `a/b` next to a packed `a`.
pub(crate) fn check_name_conflicts(
    repo: &gix::Repository,
    name: &gix::refs::FullName,
) -> Result<(), BoxError> {
    let conflict = |other: &[u8]| -> BoxError {
        format!(
            "cannot create '{}' because '{}' exists",
            name.as_bstr(),
            other.as_bstr()
        )
        .into()
    };
    let bytes = name.as_bstr().as_bytes();
    let slashes = bytes
        .iter()
        .enumerate()
        .filter(|(pos, byte)| **byte == b'/' && *pos > "refs".len())
        .map(|(pos, _)| pos);
    for pos in slashes {
        let prefix = &bytes[..pos];
        let Ok(prefix_name) = gix::refs::FullName::try_from(prefix.as_bstr()) else {
            continue;
        };
        if repo.try_find_reference(prefix_name.as_ref())?.is_some() {
            return Err(conflict(prefix));
        }
    }
    let below = format!("{}/", name.as_bstr());
    let references = repo.references()?;
    let mut iter = references.prefixed(below.as_str())?;
    if let Some(existing) = iter.next() {
        let existing = existing?;
        return Err(conflict(existing.name().as_bstr()));
    }
    Ok(())
}

/// The lock timeouts of loose refs and of `packed-refs`, from `core.filesRefLockTimeout` and
/// `core.packedRefsTimeout`, as gix's own ref edits read them.
pub(crate) fn lock_timeouts(config: &gix::config::Snapshot<'_>) -> Result<(Fail, Fail), String> {
    use gix::config::tree::Core;
    use std::time::Duration;

    let refs = Core::FILES_REF_LOCK_TIMEOUT
        .try_into_lock_timeout(config.try_integer("core.filesRefLockTimeout"))
        .map_err(|_| "a core.filesRefLockTimeout that is not a number".to_owned())?
        .unwrap_or(Fail::AfterDurationWithBackoff(Duration::from_millis(100)));
    let packed = Core::PACKED_REFS_TIMEOUT
        .try_into_lock_timeout(config.try_integer("core.packedRefsTimeout"))
        .map_err(|_| "a core.packedRefsTimeout that is not a number".to_owned())?
        .unwrap_or(Fail::AfterDurationWithBackoff(Duration::from_millis(1000)));
    Ok((refs, packed))
}

/// `repo` with objects read as they are stored: as in git, replacements (`refs/replace/`) apply to
/// the fast-forward check, but objects are selected and packed as they are stored.
pub(crate) fn without_replacements(repo: &gix::Repository) -> gix::Repository {
    let mut stored = repo.clone();
    stored.objects.ignore_replacements = true;
    stored
}

/// Whether an update from the commit `ancestor` to `descendant` is a fast-forward.
///
/// In a shallow repository, the history past the `boundary` does not count, as in git: the
/// commits there may be missing, and those that are present are not part of the history.
pub(crate) fn is_ancestor(
    repo: &gix::Repository,
    boundary: &Boundary,
    ancestor: gix::ObjectId,
    descendant: gix::ObjectId,
) -> Result<bool, BoxError> {
    if !boundary.is_empty() {
        // gix's merge base goes by the boundary that `repo` knows, which may be older than this
        // one. A shallow repository has little history, so walking all of it is acceptable.
        let walk = gix::traverse::commit::Simple::new([descendant], Cut { repo, boundary });
        for info in walk {
            if info?.id == ancestor {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    let base = repo.merge_base(ancestor, descendant)?;
    Ok(base.map(gix::Id::detach) == Some(ancestor))
}

/// How the name of a ref conflicts with the name of another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Conflict {
    /// One is a directory of the other (`a` and `a/b`).
    Name,
    /// They name the same file, or one a directory of the other, where case is ignored.
    Case,
}

/// The refs of a repository as they were read once, with what was changed since.
///
/// They are kept by the names the ref store lists. Looking a ref up by its name instead gives the
/// value of another one where the file system ignores case.
pub(crate) struct Refs {
    by_name: BTreeMap<BString, Target>,
    /// The names for each name in lower case, with `core.ignoreCase`.
    folded: Option<BTreeMap<BString, BTreeSet<BString>>>,
    head: Option<Target>,
}

impl Refs {
    /// Read `HEAD` and the refs below `refs/`. Like git, leave out those that cannot be read.
    pub(crate) fn read(repo: &gix::Repository, ignore_case: bool) -> Result<Refs, BoxError> {
        let mut refs = Refs {
            by_name: BTreeMap::new(),
            folded: ignore_case.then(BTreeMap::new),
            head: None,
        };
        for reference in repo.references()?.all()? {
            let Ok(reference) = reference else { continue };
            let reference = reference.detach();
            if reference.name.as_bstr().starts_with(b"refs/") {
                refs.insert(reference.name.as_bstr(), reference.target);
            }
        }
        refs.head = repo
            .try_find_reference("HEAD")
            .ok()
            .flatten()
            .filter(|head| head.name().as_bstr() == "HEAD")
            .map(|head| head.detach().target);
        Ok(refs)
    }

    #[cfg(test)]
    pub(crate) fn from_targets(
        targets: impl IntoIterator<Item = (&'static str, Target)>,
        ignore_case: bool,
    ) -> Refs {
        let mut refs = Refs {
            by_name: BTreeMap::new(),
            folded: ignore_case.then(BTreeMap::new),
            head: None,
        };
        for (name, target) in targets {
            if name == "HEAD" {
                refs.head = Some(target);
            } else {
                refs.insert(name.into(), target);
            }
        }
        refs
    }

    pub(crate) fn insert(&mut self, name: &BStr, target: Target) {
        self.by_name.insert(name.to_owned(), target);
        if let Some(folded) = &mut self.folded {
            folded
                .entry(fold(name))
                .or_default()
                .insert(name.to_owned());
        }
    }

    pub(crate) fn remove(&mut self, name: &BStr) {
        self.by_name.remove(name);
        if let Some(folded) = &mut self.folded {
            let key = fold(name);
            if let Some(names) = folded.get_mut(&key) {
                names.remove(name);
                if names.is_empty() {
                    folded.remove(&key);
                }
            }
        }
    }

    pub(crate) fn get(&self, name: &BStr) -> Option<&Target> {
        if name == "HEAD" {
            self.head.as_ref()
        } else {
            self.by_name.get(name)
        }
    }

    /// `name` as it is compared with others: in lower case, with `core.ignoreCase`.
    pub(crate) fn key(&self, name: &BStr) -> BString {
        if self.folded.is_some() {
            fold(name)
        } else {
            name.to_owned()
        }
    }

    /// The refs below `refs/`, sorted by name.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&BString, &Target)> {
        self.by_name.iter()
    }

    /// The value of every ref that has one, with that of `HEAD`.
    pub(crate) fn ids(&self) -> impl Iterator<Item = gix::ObjectId> + '_ {
        self.by_name
            .values()
            .chain(&self.head)
            .filter_map(|target| target.try_id().map(ToOwned::to_owned))
    }

    /// Follow `name` to the ref that holds its value.
    pub(crate) fn resolve(&self, name: &FullName) -> Result<Resolved, BoxError> {
        let mut symbolic = Vec::new();
        let mut current = name.clone();
        let value = loop {
            match self.get(current.as_bstr()) {
                None => break None,
                Some(Target::Object(id)) => break Some(*id),
                Some(Target::Symbolic(next)) => {
                    symbolic.push((current, next.clone()));
                    current = next.clone();
                }
            }
            if symbolic.len() >= MAX_REFS_READ {
                return Err(format!("too many symbolic refs from '{}'", name.as_bstr()).into());
            }
        };
        Ok(Resolved {
            name: name.clone(),
            symbolic,
            final_name: current,
            value,
        })
    }

    /// The ref that `HEAD` leads to, if it is symbolic.
    pub(crate) fn head_branch(&self) -> Option<FullName> {
        let Target::Symbolic(name) = self.head.as_ref()? else {
            return None;
        };
        Some(self.resolve(name).ok()?.final_name)
    }

    /// Whether and how the ref `name` conflicts with another one.
    pub(crate) fn conflict(&self, name: &BStr) -> Option<Conflict> {
        if conflicts(&self.by_name, name) {
            return Some(Conflict::Name);
        }
        let folded = self.folded.as_ref()?;
        let key = fold(name);
        let others = folded
            .get(&key)
            .is_some_and(|names| names.iter().any(|other| other != name));
        (others || conflicts(folded, key.as_bstr())).then_some(Conflict::Case)
    }

    /// Other spellings of `name` that differ only in the case of directories. Where the file
    /// system ignores case, `foo/b` is stored as `Foo/b` if there is a directory `Foo`, and is
    /// then listed under that name.
    pub(crate) fn other_directory_case(&self, name: &BStr) -> impl Iterator<Item = &BString> {
        let last = |name: &BStr| name.rfind_byte(b'/').map_or(0, |slash| slash + 1);
        self.folded
            .as_ref()
            .and_then(|folded| folded.get(&fold(name)))
            .into_iter()
            .flatten()
            .filter(move |other| {
                *other != name && other[last(other.as_bstr())..] == name[last(name)..]
            })
    }
}

fn fold(name: &BStr) -> BString {
    name.to_str_lossy().to_lowercase().into()
}

/// Whether one of `names` is a directory of `name`, or has it as one.
fn conflicts<V>(names: &BTreeMap<BString, V>, name: &BStr) -> bool {
    let above = name
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'/')
        .any(|(slash, _)| names.contains_key(name[..slash].as_bstr()));
    let below: BString = [name.as_bytes(), b"/"].concat().into();
    above
        || names
            .range(below.clone()..)
            .next()
            .is_some_and(|(other, _)| other.starts_with(&below))
}

/// A reflog line to append to the reflogs of one or more refs.
pub(crate) struct Lines {
    /// The reflogs, and whether each is created if it does not exist.
    to_append: Vec<(std::path::PathBuf, bool)>,
    line: BString,
}

impl Lines {
    /// Append the line to each reflog.
    pub(crate) fn append(&self) -> std::io::Result<()> {
        for (path, create) in &self.to_append {
            reflog::append(path, *create, &self.line)?;
        }
        Ok(())
    }
}

/// Writes refs and their reflogs as git does.
///
/// The ref transactions of gix 0.92 leave out reflog lines that git writes (see [`reflog`]), so a
/// line is appended here while the ref is locked, before the new value is.
pub(crate) struct Writer<'repo> {
    repo: &'repo gix::Repository,
    store: gix::refs::file::Store,
    policy: reflog::Policy,
    /// The committer of reflog lines, or why there is none, which matters only if one is written.
    committer: Result<reflog::Ident, String>,
    timeouts: (Fail, Fail),
}

impl<'repo> Writer<'repo> {
    /// Read the settings. The error says which of them cannot be used.
    pub(crate) fn new(repo: &'repo gix::Repository) -> Result<Writer<'repo>, String> {
        let config = repo.config_snapshot();
        let identity = reflog::IdentityConfig::from_config(config.plumbing())?;
        let mut store = repo.refs.clone();
        store.write_reflog = gix::refs::store::WriteReflog::Disable;
        Ok(Writer {
            repo,
            store,
            policy: reflog::Policy::from_config(&config, repo.is_bare())?,
            committer: reflog::Ident::resolve(&identity),
            timeouts: lock_timeouts(&config)?,
        })
    }

    /// Write reflog lines with `time`, unless `GIT_COMMITTER_DATE` gives another, so that they have
    /// the one of a commit.
    pub(crate) fn set_time(&mut self, time: &BStr) {
        if let Ok(committer) = &mut self.committer {
            committer.set_time(time);
        }
    }

    /// Why reflog lines cannot be written.
    pub(crate) fn committer_error(&self) -> Option<&str> {
        self.committer.as_ref().err().map(String::as_str)
    }

    /// Whether an update of the ref `name` writes a reflog line. True if that cannot be told.
    pub(crate) fn logs(&self, name: &BStr) -> bool {
        self.policy.creates(name)
            || reflog::check_place(&reflog::logs(self.repo, name), name).unwrap_or(true)
    }

    /// Set the ref at the end of `resolved` to `new`, unless its value changed since it was read.
    ///
    /// `head` is the ref that `HEAD` leads to: the line is written to the reflog of `HEAD` too if
    /// that is the one updated, and to that of each symbolic ref on the way.
    pub(crate) fn update(
        &self,
        resolved: &Resolved,
        head: Option<&FullName>,
        new: gix::ObjectId,
        message: &str,
    ) -> Result<(), BoxError> {
        let mut logs = vec![resolved.final_name.as_bstr()];
        logs.extend(resolved.symbolic.iter().map(|(name, _)| name.as_bstr()));
        if head == Some(&resolved.final_name) {
            logs.push("HEAD".into());
        }
        let expected = match resolved.value {
            Some(id) => PreviousValue::MustExistAndMatch(Target::Object(id)),
            None => PreviousValue::MustNotExist,
        };
        self.write(
            &resolved.final_name,
            Target::Object(new),
            expected,
            &logs,
            (resolved.value, new),
            message,
        )
    }

    /// Make `name` a symbolic ref to `target`, whose value is `value`. `old` is what `name` is now
    /// and the value it leads to.
    pub(crate) fn set_symbolic(
        &self,
        name: &FullName,
        target: FullName,
        value: gix::ObjectId,
        old: Option<(Target, Option<gix::ObjectId>)>,
        message: &str,
    ) -> Result<(), BoxError> {
        let (expected, old) = match old {
            Some((target, value)) => (PreviousValue::MustExistAndMatch(target), value),
            None => (PreviousValue::MustNotExist, None),
        };
        self.write(
            name,
            Target::Symbolic(target),
            expected,
            &[name.as_bstr()],
            (old, value),
            message,
        )
    }

    /// Set `HEAD` of a new repository, where its value does not matter, to the commit `id`.
    pub(crate) fn detach_new_head(&self, id: gix::ObjectId, message: &str) -> Result<(), BoxError> {
        self.write(
            &FullName::try_from("HEAD")?,
            Target::Object(id),
            PreviousValue::Any,
            &["HEAD".into()],
            (None, id),
            message,
        )
    }

    /// Make `HEAD` of a new repository point to `branch`, without a reflog line, as git does.
    pub(crate) fn point_new_head_to(&self, branch: FullName) -> Result<(), BoxError> {
        let edit = RefEdit {
            change: Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: false,
                    message: BString::default(),
                },
                expected: PreviousValue::Any,
                new: Target::Symbolic(branch),
            },
            name: FullName::try_from("HEAD")?,
            deref: false,
        };
        self.prepare([edit], self.timeouts)?.commit(None)?;
        Ok(())
    }

    fn write(
        &self,
        name: &FullName,
        target: Target,
        expected: PreviousValue,
        logs: &[&BStr],
        (old, new): (Option<gix::ObjectId>, gix::ObjectId),
        message: &str,
    ) -> Result<(), BoxError> {
        let lines = self.lines(logs, (old, new), message.into())?;
        let transaction = self.lock(name, target, expected)?;
        lines.append()?;
        transaction.commit(None)?;
        Ok(())
    }

    /// Lock `name` to set it to `target` once the transaction is committed, if its value is
    /// `expected` now. No reflog line is written: append it with [`Writer::lines()`] first.
    pub(crate) fn lock(
        &self,
        name: &FullName,
        target: Target,
        expected: PreviousValue,
    ) -> Result<gix::refs::file::Transaction<'_, '_>, BoxError> {
        self.prepare(
            [RefEdit {
                change: Change::Update {
                    log: LogChange {
                        mode: RefLog::AndReference,
                        force_create_reflog: false,
                        message: BString::default(),
                    },
                    expected,
                    new: target,
                },
                name: name.clone(),
                deref: false,
            }],
            self.timeouts,
        )
    }

    /// Lock the refs `names`, in that order, without changing them, until the returned locks are
    /// dropped, as git holds the locks of the refs it writes reflog lines for.
    ///
    /// A gix 0.92 ref transaction locks only the ref it changes, and releases the lock of one whose
    /// value does not change before it returns.
    pub(crate) fn hold(&self, names: &[&BStr]) -> Result<Vec<gix::lock::Marker>, BoxError> {
        let mut locks = Vec::new();
        for name in names {
            let path = reflog::ref_path(self.repo, name)?;
            // Like git and gix, directories made for the lock are removed after it, but never
            // `refs` or one directly below it.
            let mut boundary = reflog::ref_base(self.repo, name).to_owned();
            let mut parts = name.split(|byte| *byte == b'/');
            if parts.next() == Some(b"refs") {
                boundary.push("refs");
                if let (Some(second), Some(_)) = (parts.next(), parts.next()) {
                    boundary.push(gix::path::from_byte_slice(second)?);
                }
            }
            locks.push(gix::lock::Marker::acquire_to_hold_resource(
                path,
                self.timeouts.0,
                Some(boundary),
                Default::default(),
            )?);
        }
        Ok(locks)
    }

    /// The reflog line from `old` to `new` with `message`, for the reflogs of `logs` that are
    /// written: those that exist or that `core.logAllRefUpdates` creates. Fails if one is written
    /// and there is no committer.
    pub(crate) fn lines(
        &self,
        logs: &[&BStr],
        (old, new): (Option<gix::ObjectId>, gix::ObjectId),
        message: &BStr,
    ) -> Result<Lines, BoxError> {
        let mut to_append = Vec::new();
        for log in logs {
            let path = reflog::path(self.repo, log)?;
            // A deleted ref `a/b` may leave an empty directory where the reflog of `a` goes.
            remove_empty_directories(&path);
            let exists = reflog::check_place(&reflog::logs(self.repo, log), log)?;
            let create = self.policy.creates(log);
            if exists || create {
                to_append.push((path, create));
            }
        }
        let line = if to_append.is_empty() {
            BString::default()
        } else {
            let old = old.unwrap_or_else(|| gix::ObjectId::null(self.repo.object_hash()));
            let committer = self.committer.as_ref().map_err(String::clone)?;
            reflog::line(&old, &new, committer, message)
        };
        Ok(Lines { to_append, line })
    }

    /// Delete `refs`, given with their values, with their reflogs. If this fails before anything is
    /// changed or on the way, deleting one that is gone already succeeds.
    /// With `wait` false, locks that others hold are not waited for.
    pub(crate) fn delete(
        &self,
        refs: &[(FullName, gix::ObjectId)],
        wait: bool,
    ) -> Result<(), BoxError> {
        if refs.is_empty() {
            return Ok(());
        }
        if let [(name, _)] = refs
            && self.store.try_find(name.as_ref())?.is_none()
        {
            return Ok(());
        }
        let edits = refs.iter().map(|(name, value)| RefEdit {
            change: Change::Delete {
                expected: PreviousValue::MustExistAndMatch(Target::Object(*value)),
                log: RefLog::AndReference,
            },
            name: name.clone(),
            deref: false,
        });
        let timeouts = if wait {
            self.timeouts
        } else {
            (Fail::Immediately, Fail::Immediately)
        };
        self.prepare(edits, timeouts)?.commit(None)?;
        Ok(())
    }

    /// Lock the ref `name` to delete it with its reflog once the transaction is committed, if its
    /// value is `value` now.
    pub(crate) fn lock_deletion(
        &self,
        name: &FullName,
        value: gix::ObjectId,
    ) -> Result<gix::refs::file::Transaction<'_, '_>, BoxError> {
        self.prepare(
            [RefEdit {
                change: Change::Delete {
                    expected: PreviousValue::MustExistAndMatch(Target::Object(value)),
                    log: RefLog::AndReference,
                },
                name: name.clone(),
                deref: false,
            }],
            self.timeouts,
        )
    }

    fn prepare(
        &self,
        edits: impl IntoIterator<Item = RefEdit>,
        (refs, packed): (Fail, Fail),
    ) -> Result<gix::refs::file::Transaction<'_, '_>, BoxError> {
        Ok(self.store.transaction().prepare(edits, refs, packed)?)
    }
}

/// Write `refs`, by name, as the packed refs of a new repository, which has no other refs.
///
/// gix 0.92 locks each ref with a file of its own even if it only writes packed refs. Besides the
/// time that takes for many refs, it fails where the file system ignores case and two names differ
/// only in case, which packed refs can hold.
pub(crate) fn write_new_packed_refs(
    repo: &gix::Repository,
    refs: &BTreeMap<BString, gix::ObjectId>,
) -> Result<(), BoxError> {
    use std::io::Write;

    if refs.is_empty() {
        return Ok(());
    }
    if let Some(name) = refs.keys().find(|name| conflicts(refs, name.as_bstr())) {
        return Err(format!("'{name}' is a directory of another ref, or has one as it").into());
    }
    let mut content = b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
    for (name, id) in refs {
        content.extend_from_slice(format!("{id} ").as_bytes());
        content.extend_from_slice(name);
        content.push(b'\n');
        let object = repo.find_object(*id)?;
        if object.kind == gix::object::Kind::Tag {
            let end = object.peel_tags_to_end()?.id;
            content.extend_from_slice(format!("^{end}\n").as_bytes());
        }
    }
    let mut lock = gix::lock::File::acquire_to_update_resource(
        repo.common_dir().join("packed-refs"),
        Fail::Immediately,
        None,
        Default::default(),
    )?;
    lock.write_all(&content)?;
    lock.commit().map_err(|err| err.error)?;
    Ok(())
}

/// Remove `path` and the directories below it if it is a directory with no files in it.
fn remove_empty_directories(path: &std::path::Path) {
    if !std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
        return;
    }
    for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
        remove_empty_directories(&entry.path());
    }
    // This fails if something is left in it.
    let _ = std::fs::remove_dir(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [&str; 3] = ["refs/heads/a", "refs/heads/Dir/x", "refs/heads/b/c"];

    fn refs(ignore_case: bool) -> Refs {
        let id = gix::ObjectId::null(gix::hash::Kind::Sha1);
        Refs::from_targets(NAMES.map(|name| (name, Target::Object(id))), ignore_case)
    }

    #[test]
    fn conflicts_are_found_by_directories_and_case() {
        use Conflict::{Case, Name};
        for (name, with_case, without_case) in [
            ("refs/heads/a", None, None),
            ("refs/heads/a/x", Some(Name), Some(Name)),
            ("refs/heads/b", Some(Name), Some(Name)),
            ("refs/heads/A", None, Some(Case)),
            ("refs/heads/A/x", None, Some(Case)),
            ("refs/heads/B", None, Some(Case)),
            ("refs/heads/dir/x", None, Some(Case)),
            ("refs/heads/dir/y", None, None),
            ("refs/heads/ab", None, None),
        ] {
            assert_eq!(refs(false).conflict(name.into()), with_case, "{name}");
            assert_eq!(refs(true).conflict(name.into()), without_case, "{name}");
        }
        let mut changed = refs(true);
        changed.remove("refs/heads/a".into());
        assert_eq!(changed.conflict("refs/heads/A/x".into()), None);
    }

    #[test]
    fn only_directories_may_differ_in_case_for_another_spelling() {
        let others = |refs: &Refs, name: &str| -> Vec<String> {
            refs.other_directory_case(name.into())
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(
            others(&refs(true), "refs/heads/dir/x"),
            ["refs/heads/Dir/x"]
        );
        assert!(others(&refs(true), "refs/heads/Dir/x").is_empty());
        assert!(others(&refs(true), "refs/heads/A").is_empty());
        assert!(others(&refs(false), "refs/heads/dir/x").is_empty());
    }

    #[test]
    fn symbolic_refs_are_followed_as_far_as_git_follows_them() {
        let name = |name: &str| FullName::try_from(name).expect("a valid name");
        let id = gix::ObjectId::null(gix::hash::Kind::Sha1);
        let refs = Refs::from_targets(
            [
                ("HEAD", Target::Symbolic(name("refs/heads/alias"))),
                (
                    "refs/heads/alias",
                    Target::Symbolic(name("refs/heads/main")),
                ),
                ("refs/heads/main", Target::Object(id)),
                ("refs/heads/loop", Target::Symbolic(name("refs/heads/loop"))),
            ],
            false,
        );
        let resolved = refs.resolve(&name("refs/heads/alias")).expect("resolved");
        assert_eq!(resolved.final_name, name("refs/heads/main"));
        assert_eq!(resolved.value, Some(id));
        assert_eq!(refs.head_branch(), Some(name("refs/heads/main")));
        assert!(refs.resolve(&name("refs/heads/loop")).is_err());
    }
}

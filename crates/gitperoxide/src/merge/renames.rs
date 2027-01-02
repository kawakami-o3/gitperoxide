//! Whether git may pair the files that were renamed in another way than gix.
//!
//! git leaves out sources that the other side did not change, and prefers destinations in the
//! directory that most files of a directory moved to. gix does neither, so where several files are
//! similar to each other, the two may take different ones for the same file. A merge then puts a
//! change into another file, or misses a conflict. Such merges are refused where the pairs are not
//! the only possible ones.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};

use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::diff::rewrites::tracker::{self, ChangeKind};
use gix::diff::rewrites::{Copies, CopySource, Tracker};
use gix::merge::plumbing::tree::Conflict;
use gix::objs::tree::{EntryKind, EntryMode};

use super::Error;

/// What is at a path.
type Entry = (EntryMode, ObjectId);

/// The files, symbolic links and submodules at paths.
pub(super) type Entries = BTreeMap<BString, Entry>;

type File<'a> = (&'a BString, &'a Entry);

/// The entries that differ between the trees `old` and `new`: those of `old`, and those of `new`.
pub(super) fn changes(
    repo: &gix::Repository,
    old: ObjectId,
    new: ObjectId,
) -> Result<(Entries, Entries), Error> {
    use gix::object::tree::diff::ChangeDetached as Change;

    let (old, new) = (
        repo.find_tree(old).map_err(Error::objects)?,
        repo.find_tree(new).map_err(Error::objects)?,
    );
    let (mut before, mut after) = (Entries::new(), Entries::new());
    let changes = repo
        .diff_tree_to_tree(Some(&old), Some(&new), Some(gix::diff::Options::default()))
        .map_err(Error::objects)?;
    for change in changes {
        let (location, old, new) = match change {
            Change::Addition {
                location,
                entry_mode,
                id,
                ..
            } => (location, None, Some((entry_mode, id))),
            Change::Deletion {
                location,
                entry_mode,
                id,
                ..
            } => (location, Some((entry_mode, id)), None),
            Change::Modification {
                location,
                previous_entry_mode,
                previous_id,
                entry_mode,
                id,
            } => (
                location,
                Some((previous_entry_mode, previous_id)),
                Some((entry_mode, id)),
            ),
            Change::Rewrite { .. } => unreachable!("rewrites are not looked for"),
        };
        for (entry, entries) in [(old, &mut before), (new, &mut after)] {
            if let Some(entry) = entry.filter(|(mode, _)| !mode.is_tree()) {
                entries.insert(location.clone(), entry);
            }
        }
    }
    Ok((before, after))
}

/// The entry at `path` in `tree`. There is none below a submodule, whose commit the repository need
/// not have.
fn entry_at(tree: &gix::Tree<'_>, path: &BStr) -> Result<Option<Entry>, Error> {
    let mut tree = tree.clone();
    let mut names = path.split(|byte| *byte == b'/').peekable();
    while let Some(name) = names.next() {
        let found = tree
            .find_entry(name)
            .map(|entry| (entry.mode(), entry.object_id()));
        let Some((mode, id)) = found else {
            return Ok(None);
        };
        if names.peek().is_none() {
            return Ok(Some((mode, id)));
        }
        if !mode.is_tree() {
            return Ok(None);
        }
        tree = tree.repo().find_tree(id).map_err(Error::objects)?;
    }
    Ok(None)
}

/// The directories that lead to `path`, without the root.
fn parents(path: &BStr) -> impl Iterator<Item = &BStr> {
    path.find_iter(b"/").map(|at| path[..at].as_bstr())
}

/// A file, a symbolic link or a submodule: only entries of one kind are paired.
fn kind(mode: EntryMode) -> EntryKind {
    match mode.kind() {
        EntryKind::BlobExecutable => EntryKind::Blob,
        kind => kind,
    }
}

/// Looks for similar files.
pub(super) struct Search<'a, 'b> {
    pub(super) repo: &'a gix::Repository,
    pub(super) diff: &'a mut gix::diff::blob::Platform,
    /// The attributes that [`Self::diff`] uses.
    pub(super) attributes: &'a mut gix::AttributeStack<'b>,
    /// The diff drivers of the configuration.
    pub(super) diff_drivers: &'a HashSet<BString>,
    pub(super) should_interrupt: &'a AtomicBool,
}

/// A file that the tracker of gix compares.
#[derive(Clone)]
struct Candidate {
    kind: ChangeKind,
    mode: EntryMode,
    id: ObjectId,
}

impl tracker::Change for Candidate {
    fn id(&self) -> Option<&gix::oid> {
        Some(&self.id)
    }

    fn kind(&self) -> ChangeKind {
        self.kind
    }

    fn entry_mode(&self) -> EntryMode {
        self.mode
    }
}

impl Search<'_, '_> {
    /// Each of `destinations` that is similar to any of `sources`, with one of those.
    ///
    /// gix compares them, as another measure would differ from that of the merge close to the
    /// limit.
    fn similar(
        &mut self,
        sources: &[File<'_>],
        destinations: &[File<'_>],
    ) -> Result<Vec<(BString, BString)>, Error> {
        if self.should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        let mut found = Vec::new();
        if sources.is_empty() || destinations.is_empty() {
            return Ok(found);
        }
        let mut tracker = Tracker::new(gix::diff::Rewrites {
            // Without these, each source is found for one destination only.
            copies: Some(Copies {
                source: CopySource::FromSetOfModifiedFiles,
                percentage: Some(0.5),
            }),
            percentage: Some(0.5),
            limit: 0,
            track_empty: false,
        });
        for (kind, files) in [
            (ChangeKind::Deletion, sources),
            (ChangeKind::Addition, destinations),
        ] {
            for (path, (mode, id)) in files {
                let candidate = Candidate {
                    kind,
                    mode: *mode,
                    id: *id,
                };
                tracker.try_push_change(candidate, path.as_bstr());
            }
        }
        tracker
            .emit(
                |destination, source| {
                    if let Some(source) = source {
                        found.push((destination.location.to_owned(), source.location.to_owned()));
                    }
                    ControlFlow::Continue(())
                },
                self.diff,
                &self.repo.objects,
                |_| Ok::<(), std::convert::Infallible>(()),
                Default::default(),
            )
            .map_err(Error::objects)?;
        Ok(found)
    }

    /// Why git may merge the trees `sides`, in which `changed` differs from the merge base, in
    /// another way than gix, if it may. `limit` is the limit of renamed files.
    pub(super) fn problem(
        &mut self,
        changed: &[(Entries, Entries); 2],
        sides: [ObjectId; 2],
        limit: u32,
    ) -> Result<Option<&'static str>, Error> {
        for (at, tree) in sides.into_iter().enumerate() {
            let (side, other) = (&changed[at], &changed[1 - at]);
            if kind_changes_and_both_add(side, other) {
                return Ok(Some(
                    "a file that one side removed and the other replaced by something else, next \
                     to a path that both added",
                ));
            }
            if let Some(problem) = self.pairs_differ(tree, side, other, limit)? {
                return Ok(Some(problem));
            }
        }
        Ok(None)
    }

    /// Why git may pair files that `side` (whose tree is `tree`) renamed in another way.
    fn pairs_differ(
        &mut self,
        tree: ObjectId,
        side: &(Entries, Entries),
        other: &(Entries, Entries),
        limit: u32,
    ) -> Result<Option<&'static str>, Error> {
        let empty = ObjectId::empty_blob(self.repo.object_hash());
        let only_in = |entries: &'_ Entries, others: &Entries| -> Vec<BString> {
            entries
                .iter()
                .filter(|(path, (_, id))| !others.contains_key(*path) && *id != empty)
                .map(|(path, _)| path.clone())
                .collect()
        };
        let (gone, new) = (only_in(&side.0, &side.1), only_in(&side.1, &side.0));
        let files = |paths: &'_ [BString], entries: &'_ Entries| -> Vec<(BString, Entry)> {
            paths
                .iter()
                .map(|path| (path.clone(), entries[path]))
                .collect()
        };
        let (gone, new) = (files(&gone, &side.0), files(&new, &side.1));
        if gone.is_empty() || new.is_empty() {
            return Ok(None);
        }
        let moved_into = self.removed_directories_with_additions(tree, other)?;
        let is_relevant = |path: &BString| {
            other.0.contains_key(path)
                || parents(path.as_bstr()).any(|dir| moved_into.contains(dir))
        };

        // git and gix both pair identical files first, which settles those that are unique.
        let key = |(mode, id): &Entry| (kind(*mode), *id);
        let mut count: HashMap<_, (usize, usize)> = HashMap::new();
        for (_, entry) in &gone {
            count.entry(key(entry)).or_default().0 += 1;
        }
        for (_, entry) in &new {
            count.entry(key(entry)).or_default().1 += 1;
        }
        let settled: HashSet<_> = gone
            .iter()
            .filter(|(path, entry)| is_relevant(path) && count[&key(entry)] == (1, 1))
            .map(|(_, entry)| key(entry))
            .collect();
        let product = gone.len() as u64 * new.len() as u64;
        let open = |files: &'_ [(BString, Entry)]| -> Vec<usize> {
            (0..files.len())
                .filter(|at| !settled.contains(&key(&files[*at].1)))
                .collect()
        };
        let (open_gone, open_new) = (open(&gone), open(&new));
        let gone: Vec<File<'_>> = open_gone.iter().map(|at| as_file(&gone[*at])).collect();
        let new: Vec<File<'_>> = open_new.iter().map(|at| as_file(&new[*at])).collect();
        let wanted: Vec<File<'_>> = gone
            .iter()
            .copied()
            .filter(|(path, _)| is_relevant(path))
            .collect();
        if wanted.is_empty() {
            return Ok(None);
        }
        for file in gone.iter().chain(&new) {
            if self.is_text_to_gix_only(file)? {
                return Ok(Some(
                    "a renamed binary file with CRLF line ends, whose attribute diff names a \
                     driver that is not configured",
                ));
            }
        }
        // git counts without the sources that are not relevant, so only gix may leave out the
        // comparison.
        let is_over_limit = product > u64::from(limit) * u64::from(limit);
        Ok((is_over_limit || self.is_ambiguous(&wanted, &gone, &new)?).then_some(
            "renamed files of which several are similar to each other, so that it is not certain \
             which became which",
        ))
    }

    /// Whether gix compares a file as text that git takes for binary, and the two differ on how
    /// similar it is to others: CR before LF counts in binary files only. gix takes any value of
    /// the attribute `diff` for text, and git looks at the content if there is no driver of that
    /// name.
    fn is_text_to_gix_only(&mut self, (path, (mode, id)): &File<'_>) -> Result<bool, Error> {
        if kind(*mode) != EntryKind::Blob {
            return Ok(false);
        }
        let mut found = self.attributes.selected_attribute_matches(["diff"]);
        self.attributes
            .at_entry(path.as_bstr(), None)
            .map_err(Error::objects)?
            .matching_attributes(&mut found);
        let state = found.iter_selected().next().map(|m| m.assignment.state);
        let Some(gix::attrs::StateRef::Value(name)) = state else {
            return Ok(false);
        };
        if self.diff_drivers.contains(name.as_bstr()) {
            return Ok(false);
        }
        let data = &self.repo.find_object(*id).map_err(Error::objects)?.data;
        Ok(data[..data.len().min(8000)].contains(&0) && data.contains_str("\r\n"))
    }

    /// Whether any of `wanted`, which are among `gone`, is similar to several of `new`, or to one
    /// that is similar to another of `gone` too.
    fn is_ambiguous(
        &mut self,
        wanted: &[File<'_>],
        gone: &[File<'_>],
        new: &[File<'_>],
    ) -> Result<bool, Error> {
        let found = self.similar(wanted, new)?;
        let mut seen = HashSet::new();
        if !found.iter().all(|(_, source)| seen.insert(source)) {
            return Ok(true);
        }
        // Looking for another source of each destination on its own would compare all files as
        // often as there are destinations. Instead, all are compared at once with those sources
        // whose number has another bit at one place than that of the source found: any other source
        // differs from it at one place at least.
        let number: HashMap<&BString, usize> = gone
            .iter()
            .enumerate()
            .map(|(at, (path, _))| (*path, at))
            .collect();
        let by_path: HashMap<&BString, File<'_>> = new.iter().map(|file| (file.0, *file)).collect();
        let bits = usize::BITS - (gone.len() - 1).leading_zeros();
        for bit in 0..bits {
            for value in [0, 1] {
                let sources: Vec<File<'_>> = gone
                    .iter()
                    .enumerate()
                    .filter(|(at, _)| (at >> bit) & 1 == value)
                    .map(|(_, file)| *file)
                    .collect();
                let destinations: Vec<File<'_>> = found
                    .iter()
                    .filter(|(_, source)| (number[source] >> bit) & 1 != value)
                    .map(|(destination, _)| by_path[destination])
                    .collect();
                if !self.similar(&sources, &destinations)?.is_empty() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// The directories that `tree` does not have, and below which the other side added a file.
    fn removed_directories_with_additions(
        &self,
        tree: ObjectId,
        other: &(Entries, Entries),
    ) -> Result<BTreeSet<BString>, Error> {
        let tree = self.repo.find_tree(tree).map_err(Error::objects)?;
        let dirs: BTreeSet<&BStr> = other
            .1
            .keys()
            .filter(|path| !other.0.contains_key(*path))
            .flat_map(|path| parents(path.as_bstr()))
            .collect();
        let mut removed = BTreeSet::new();
        for dir in dirs {
            if !entry_at(&tree, dir)?.is_some_and(|(mode, _)| mode.is_tree()) {
                removed.insert(dir.to_owned());
            }
        }
        Ok(removed)
    }

    /// Whether content was merged at a path where both of `sides` have the same file. A rename
    /// arrived there then, and git keeps the file of one side as it is.
    pub(super) fn merged_same_files(
        &self,
        conflicts: &[Conflict],
        sides: [ObjectId; 2],
    ) -> Result<bool, Error> {
        let ours = self.repo.find_tree(sides[0]).map_err(Error::objects)?;
        let theirs = self.repo.find_tree(sides[1]).map_err(Error::objects)?;
        for conflict in conflicts.iter().filter(|c| c.content_merge().is_some()) {
            for path in paths_of(conflict) {
                if let (Some((_, ours)), Some((_, theirs))) =
                    (entry_at(&ours, path)?, entry_at(&theirs, path)?)
                    && ours == theirs
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// The paths of both sides of `conflict`, and those they were renamed from.
pub(super) fn paths_of(conflict: &Conflict) -> [&BStr; 4] {
    [
        conflict.ours.location(),
        conflict.ours.source_location(),
        conflict.theirs.location(),
        conflict.theirs.source_location(),
    ]
}

fn as_file((path, entry): &(BString, Entry)) -> File<'_> {
    (path, entry)
}

/// The paths of files that may be merged twice, which [`Conflict`]s do not tell: where one side
/// renames a file that the other changed to a path where that one added a file too, the changes are
/// merged first, and the result with the file added.
pub(super) fn merged_twice<'a>(changed: &'a [(Entries, Entries); 2]) -> BTreeSet<&'a BString> {
    let [ours, theirs] = changed;
    let renamed = [(ours, theirs), (theirs, ours)]
        .into_iter()
        .flat_map(|(side, other)| {
            let is_gone = |path: &&BString| !side.1.contains_key(*path);
            let is_changed = |path: &&BString| other.1.contains_key(*path);
            side.0.keys().filter(is_gone).filter(is_changed)
        });
    let mut paths: BTreeSet<&'a BString> = renamed.collect();
    let count = paths.len();
    let is_added = |path: &&BString| {
        theirs.1.contains_key(*path) && !ours.0.contains_key(*path) && !theirs.0.contains_key(*path)
    };
    paths.extend(ours.1.keys().filter(is_added));
    if count == 0 || paths.len() == count {
        paths.clear();
    }
    paths
}

/// Whether `other` changed the kind of something that `side` removed or renamed, and both added
/// something at the same path. gix may drop the file of one side there.
fn kind_changes_and_both_add(side: &(Entries, Entries), other: &(Entries, Entries)) -> bool {
    let changes_kind = side.0.iter().any(|(path, (was, _))| {
        !side.1.contains_key(path)
            && other
                .1
                .get(path)
                .is_some_and(|(now, _)| kind(*now) != kind(*was))
    });
    let is_added = |path: &BString, (before, after): &(Entries, Entries)| {
        !before.contains_key(path) && after.contains_key(path)
    };
    changes_kind
        && side
            .1
            .keys()
            .any(|path| is_added(path, side) && is_added(path, other))
}

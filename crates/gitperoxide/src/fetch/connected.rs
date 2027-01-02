//! Checking that all objects are there before a ref points to them, as git's `check_connected`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use gix::ObjectId;
use gix::object::Kind;

use super::Error;
use crate::lookup;
use crate::shallow::{Boundary, Cut};

/// git's default for `core.deltaBaseCacheLimit`.
const PACK_CACHE_BYTES: usize = 96 << 20;

/// Why [`check()`] did not find everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    /// An object is missing or cannot be read.
    Incomplete,
    Interrupted,
}

impl From<Stop> for Error {
    fn from(stop: Stop) -> Error {
        match stop {
            Stop::Incomplete => Error::Incomplete,
            Stop::Interrupted => Error::Interrupted,
        }
    }
}

/// The commit `id` leads to, directly or through tags. `None` also if an object cannot be read.
pub(crate) fn commit(repo: &gix::Repository, id: ObjectId) -> Option<ObjectId> {
    match end_of_tags(repo, id)? {
        (id, Kind::Commit) => Some(id),
        _ => None,
    }
}

fn end_of_tags(repo: &gix::Repository, id: ObjectId) -> Option<(ObjectId, Kind)> {
    let object = repo.find_object(id).ok()?.peel_tags_to_end().ok()?;
    Some((object.id, object.kind))
}

/// Check that everything `ids` lead to is there, as far as it is not reachable from `known`, the
/// values of the repository's refs. Those that lead to no commit that can be read are left out.
/// History ends at `shallow`, the boundary of a shallow repository.
pub(crate) fn check(
    repo: &gix::Repository,
    ids: impl IntoIterator<Item = ObjectId>,
    known: impl IntoIterator<Item = ObjectId>,
    shallow: &Boundary,
    should_interrupt: &AtomicBool,
) -> Result<(), Stop> {
    // Trees of one history are mostly stored as differences from each other. Keeping what they are
    // based on halves the time for a large repository.
    let mut repo = repo.clone();
    repo.objects.set_pack_cache(|| {
        Box::new(gix_pack::cache::lru::MemoryCappedHashmap::new(
            PACK_CACHE_BYTES,
        ))
    });
    let repo = &repo;
    let mut objects = Objects {
        repo,
        shallow,
        seen: HashSet::new(),
        should_interrupt,
    };
    let mut tips = Vec::new();
    for id in ids {
        match end_of_tags(repo, id).ok_or(Stop::Incomplete)? {
            (id, Kind::Commit) => tips.push(id),
            (id, Kind::Tree) => objects.require_tree(id)?,
            // It was read, so it is there.
            _ => {}
        }
    }
    if tips.is_empty() {
        return Ok(());
    }
    let hidden: HashSet<ObjectId> = known
        .into_iter()
        .filter_map(|id| commit(repo, id))
        .collect();
    let commits = match objects.walk(&tips, &hidden) {
        // The history of one of the refs cannot be read. Check everything instead.
        Err(Stop::Incomplete) if !hidden.is_empty() => objects.walk(&tips, &HashSet::new())?,
        commits => commits?,
    };
    let walked: HashSet<ObjectId> = commits.iter().copied().collect();

    let mut trees = Vec::with_capacity(commits.len());
    let mut boundary = HashSet::new();
    for id in commits {
        let commit = repo.find_commit(id).map_err(|_| Stop::Incomplete)?;
        trees.push(commit.tree_id().map_err(|_| Stop::Incomplete)?.detach());
        if !shallow.contains(&id) {
            boundary.extend(
                commit
                    .parent_ids()
                    .map(|parent| parent.detach())
                    .filter(|parent| !walked.contains(parent)),
            );
        }
    }
    // What the commits have in common with those before them need not be checked again. If that
    // cannot be read, more is checked.
    for id in boundary {
        objects.check_interrupt()?;
        let tree = repo
            .find_commit(id)
            .ok()
            .and_then(|commit| commit.tree_id().ok().map(|tree| tree.detach()));
        if let Some(tree) = tree {
            objects.skip_tree(tree)?;
        }
    }
    for tree in trees {
        objects.require_tree(tree)?;
    }
    Ok(())
}

struct Objects<'a> {
    repo: &'a gix::Repository,
    shallow: &'a Boundary,
    /// The objects that are known to be there, with what is below them.
    seen: HashSet<ObjectId>,
    should_interrupt: &'a AtomicBool,
}

impl Objects<'_> {
    fn check_interrupt(&self) -> Result<(), Stop> {
        if self.should_interrupt.load(Ordering::Relaxed) {
            return Err(Stop::Interrupted);
        }
        Ok(())
    }

    /// The commits reachable from `tips` but not from `hidden`.
    fn walk(&self, tips: &[ObjectId], hidden: &HashSet<ObjectId>) -> Result<Vec<ObjectId>, Stop> {
        // This does not use the commit-graph, which may have commits whose objects are gone.
        let objects = Cut {
            repo: self.repo,
            boundary: self.shallow,
        };
        let walk = gix::traverse::commit::Simple::new(tips.iter().copied(), objects)
            .hide(hidden.iter().copied())
            .map_err(|_| Stop::Incomplete)?;
        let mut commits = Vec::new();
        for info in walk {
            self.check_interrupt()?;
            commits.push(info.map_err(|_| Stop::Incomplete)?.id);
        }
        Ok(commits)
    }

    /// Fail unless `tree` and everything below it is there.
    fn require_tree(&mut self, tree: ObjectId) -> Result<(), Stop> {
        let mut pending = vec![tree];
        while let Some(id) = pending.pop() {
            if !self.seen.insert(id) {
                continue;
            }
            self.check_interrupt()?;
            for (id, is_tree) in self.entries(id).ok_or(Stop::Incomplete)? {
                if is_tree {
                    pending.push(id);
                } else if self.seen.insert(id) && !lookup::has(self.repo, id) {
                    return Err(Stop::Incomplete);
                }
            }
        }
        Ok(())
    }

    /// Take `tree` and everything below it as there, if its trees can be read.
    fn skip_tree(&mut self, tree: ObjectId) -> Result<(), Stop> {
        let mut found = HashSet::new();
        let mut pending = vec![tree];
        while let Some(id) = pending.pop() {
            if self.seen.contains(&id) || !found.insert(id) {
                continue;
            }
            self.check_interrupt()?;
            let Some(entries) = self.entries(id) else {
                return Ok(());
            };
            for (id, is_tree) in entries {
                if is_tree {
                    pending.push(id);
                } else {
                    found.insert(id);
                }
            }
        }
        self.seen.extend(found);
        Ok(())
    }

    /// The entries of the tree `id` other than submodules, and whether each is a tree.
    fn entries(&self, id: ObjectId) -> Option<Vec<(ObjectId, bool)>> {
        let tree = self.repo.find_tree(id).ok()?;
        let decoded = tree.decode().ok()?;
        Some(
            decoded
                .entries
                .iter()
                .filter(|entry| !entry.mode.is_commit())
                .map(|entry| (entry.oid.to_owned(), entry.mode.is_tree()))
                .collect(),
        )
    }
}

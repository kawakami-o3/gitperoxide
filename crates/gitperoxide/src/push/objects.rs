//! Deciding which objects to send: everything reachable from the new tip that is not reachable
//! from what the remote already has.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use super::Error;
use crate::lookup;

/// Return the objects to send so that the remote can reach `new` from objects it has.
///
/// `haves` are object ids the remote advertised and that exist locally. Commits are walked from
/// `new`, hiding commits reachable from `haves`. Trees and blobs reachable from the trees of the
/// boundary commits (the hidden commits the walk stops at) are not sent, as git does; objects the
/// remote has only through other history may be sent again, which is harmless.
pub(crate) fn to_send(
    repo: &gix::Repository,
    tips: &[gix::ObjectId],
    haves: &[gix::ObjectId],
    should_interrupt: &AtomicBool,
) -> Result<Vec<gix::ObjectId>, Error> {
    let hidden: Vec<gix::ObjectId> = haves
        .iter()
        .filter_map(|id| peel_to_commit(repo, *id).transpose())
        .collect::<Result<_, _>>()?;

    let walk = repo
        .rev_walk(tips.iter().copied())
        .with_hidden(hidden.iter().copied())
        .all()
        .map_err(|err| Error::Objects(err.into()))?;
    let mut commits = Vec::new();
    for info in walk {
        if should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        let info = info.map_err(|err| Error::Objects(err.into()))?;
        commits.push(info.id);
    }
    let walked: HashSet<gix::ObjectId> = commits.iter().copied().collect();

    // Like git's `pack-objects --shallow`, the commits at the shallow boundary have no parents,
    // even where the parents are present.
    let shallow: HashSet<gix::ObjectId> = repo
        .shallow_commits()
        .map_err(|err| Error::Objects(err.into()))?
        .map(|commits| commits.iter().copied().collect())
        .unwrap_or_default();
    let mut boundary: HashSet<gix::ObjectId> = hidden.iter().copied().collect();
    for id in commits.iter().filter(|id| !shallow.contains(*id)) {
        let commit = repo
            .find_commit(*id)
            .map_err(|err| Error::Objects(err.into()))?;
        for parent in commit.parent_ids() {
            let parent = parent.detach();
            if !walked.contains(&parent) && lookup::has(repo, parent) {
                boundary.insert(parent);
            }
        }
    }

    let mut uninteresting = HashSet::new();
    for id in boundary {
        let tree = commit_tree(repo, id)?;
        collect_tree(repo, tree, &mut uninteresting, should_interrupt)?;
    }

    let mut out = commits.clone();
    let mut seen = HashSet::new();
    for id in &commits {
        let tree = commit_tree(repo, *id)?;
        add_tree(
            repo,
            tree,
            &uninteresting,
            &mut seen,
            &mut out,
            should_interrupt,
        )?;
    }
    Ok(out)
}

/// The commit `id` points to, directly or through tags, or `None` if it does not point to one.
pub(crate) fn peel_to_commit(
    repo: &gix::Repository,
    id: gix::ObjectId,
) -> Result<Option<gix::ObjectId>, Error> {
    let object = repo
        .find_object(id)
        .map_err(|err| Error::Objects(err.into()))?;
    match object.peel_tags_to_end() {
        Ok(peeled) if peeled.kind == gix::object::Kind::Commit => Ok(Some(peeled.id)),
        Ok(_) => Ok(None),
        Err(err) => Err(Error::Objects(err.into())),
    }
}

/// The tag objects from `id` down to the first object that is not a tag, and that object if it is
/// a commit. For a commit `id`, the list is empty and the commit is `id` itself.
pub(crate) fn tag_chain(
    repo: &gix::Repository,
    mut id: gix::ObjectId,
) -> Result<(Vec<gix::ObjectId>, Option<gix::ObjectId>), Error> {
    let mut tags = Vec::new();
    loop {
        let object = repo
            .find_object(id)
            .map_err(|err| Error::Objects(err.into()))?;
        match object.kind {
            gix::object::Kind::Tag => {
                let target = object
                    .into_tag()
                    .target_id()
                    .map_err(|err| Error::Objects(err.into()))?
                    .detach();
                if tags.contains(&id) {
                    return Err(Error::Objects(format!("tag {id} refers to itself").into()));
                }
                tags.push(id);
                id = target;
            }
            gix::object::Kind::Commit => return Ok((tags, Some(id))),
            _ => return Ok((tags, None)),
        }
    }
}

fn commit_tree(repo: &gix::Repository, id: gix::ObjectId) -> Result<gix::ObjectId, Error> {
    repo.find_commit(id)
        .and_then(|commit| commit.tree_id().map(|id| id.detach()))
        .map_err(|err| Error::Objects(err.into()))
}

/// Add `tree` and everything below it to `set`.
fn collect_tree(
    repo: &gix::Repository,
    tree: gix::ObjectId,
    set: &mut HashSet<gix::ObjectId>,
    should_interrupt: &AtomicBool,
) -> Result<(), Error> {
    let mut stack = vec![tree];
    while let Some(id) = stack.pop() {
        if !set.insert(id) {
            continue;
        }
        if should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        for entry in tree_entries(repo, id)? {
            if entry.mode.is_tree() {
                stack.push(entry.oid);
            } else if !entry.mode.is_commit() {
                set.insert(entry.oid);
            }
        }
    }
    Ok(())
}

/// Append `tree` and the objects below it to `out`, skipping uninteresting and already added ones.
fn add_tree(
    repo: &gix::Repository,
    tree: gix::ObjectId,
    uninteresting: &HashSet<gix::ObjectId>,
    seen: &mut HashSet<gix::ObjectId>,
    out: &mut Vec<gix::ObjectId>,
    should_interrupt: &AtomicBool,
) -> Result<(), Error> {
    let mut stack = vec![tree];
    while let Some(id) = stack.pop() {
        if uninteresting.contains(&id) || !seen.insert(id) {
            continue;
        }
        if should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        out.push(id);
        for entry in tree_entries(repo, id)? {
            if entry.mode.is_tree() {
                stack.push(entry.oid);
            } else if !entry.mode.is_commit()
                && !uninteresting.contains(&entry.oid)
                && seen.insert(entry.oid)
            {
                out.push(entry.oid);
            }
        }
    }
    Ok(())
}

struct Entry {
    mode: gix::object::tree::EntryMode,
    oid: gix::ObjectId,
}

fn tree_entries(repo: &gix::Repository, id: gix::ObjectId) -> Result<Vec<Entry>, Error> {
    let tree = repo
        .find_tree(id)
        .map_err(|err| Error::Objects(err.into()))?;
    let decoded = tree.decode().map_err(|err| Error::Objects(err.into()))?;
    Ok(decoded
        .entries
        .iter()
        .map(|entry| Entry {
            mode: entry.mode,
            oid: entry.oid.to_owned(),
        })
        .collect())
}

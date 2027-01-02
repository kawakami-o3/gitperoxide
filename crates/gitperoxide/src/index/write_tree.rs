//! Writing the tree of an index.

use std::collections::BTreeSet;

use gix::bstr::{BStr, BString, ByteSlice};
use gix::index::entry::{Flags, Mode};
use gix::objs::tree::{Entry, EntryKind};

use super::{Error, names};
use crate::git_config::{entries, git_bool};
use crate::lookup;

struct Leaf<'a> {
    path: &'a BStr,
    /// None for an intent-to-add entry, which is not part of the tree.
    entry: Option<(EntryKind, gix::ObjectId)>,
}

pub(super) fn run(
    repo: &gix::Repository,
    index: &gix::index::State,
) -> Result<gix::ObjectId, Error> {
    let config = repo.config_snapshot();
    if config.string("extensions.compatObjectFormat").is_some() {
        return Err(Error::Unsupported(
            "repositories with extensions.compatObjectFormat".into(),
        ));
    }
    crate::git_config::check_storage(config.plumbing()).map_err(Error::Unsupported)?;
    crate::git_config::check_shared_repository(&config).map_err(Error::Unsupported)?;
    if index.object_hash() != repo.object_hash() {
        return Err(Error::Unsupported(format!(
            "an index with {} objects in a repository with {} objects",
            index.object_hash(),
            repo.object_hash()
        )));
    }
    if index.is_sparse() {
        return Err(Error::Unsupported("a sparse index".into()));
    }
    let leaves = check(repo, index)?;
    write_leaves(repo, &leaves)
}

fn write(repo: &gix::Repository, tree: &gix::objs::Tree) -> Result<gix::ObjectId, Error> {
    Ok(repo
        .write_object(tree)
        .map_err(Error::boxed(Error::Objects))?
        .detach())
}

/// Check every entry, before anything is written.
fn check<'a>(repo: &gix::Repository, index: &'a gix::index::State) -> Result<Vec<Leaf<'a>>, Error> {
    let rules = names::Rules::new(repo);
    let has_promisor = has_promisor_remote(repo)?;
    let objects = lookup::current(repo);
    let mut leaves: Vec<Leaf<'a>> = Vec::with_capacity(index.entries().len());
    let mut files: BTreeSet<&BStr> = BTreeSet::new();
    for entry in index.entries() {
        if entry.flags.contains(Flags::REMOVE) {
            continue;
        }
        let path = entry.path(index);
        if entry.stage_raw() != 0 {
            return Err(Error::Unmerged(path.to_owned()));
        }
        if let Some(last) = leaves.last()
            && last.path >= path
        {
            return Err(Error::InvalidIndex(format!(
                "'{path}' comes after '{}'",
                last.path
            )));
        }
        rules.check(path, entry.mode == Mode::SYMLINK)?;
        // A file sorts before what is below a directory of its name.
        if let Some(file) = names::parents(path).find(|dir| files.contains(dir)) {
            return Err(Error::InvalidIndex(format!(
                "both '{file}' and '{path}' are in it"
            )));
        }
        files.insert(path);
        let invalid = |reason: String| Error::InvalidEntry {
            path: path.to_owned(),
            reason,
        };
        let kind = match entry.mode {
            Mode::FILE => EntryKind::Blob,
            Mode::FILE_EXECUTABLE => EntryKind::BlobExecutable,
            Mode::SYMLINK => EntryKind::Link,
            Mode::COMMIT => EntryKind::Commit,
            other => return Err(invalid(format!("its mode is {:o}", other.bits()))),
        };
        if entry.id.is_null() {
            return Err(invalid("its object id is null".into()));
        }
        // As git, which would fetch other objects that a partial clone leaves out.
        let may_be_missing = kind == EntryKind::Commit
            || (has_promisor && entry.flags.contains(Flags::SKIP_WORKTREE));
        if !may_be_missing && !lookup::has(&objects, entry.id) {
            return Err(invalid(format!(
                "the object {} is not in the repository",
                entry.id
            )));
        }
        leaves.push(Leaf {
            path,
            entry: (!entry.flags.contains(Flags::INTENT_TO_ADD)).then_some((kind, entry.id)),
        });
    }
    Ok(leaves)
}

/// Whether git takes the repository for a partial clone.
fn has_promisor_remote(repo: &gix::Repository) -> Result<bool, Error> {
    let snapshot = repo.config_snapshot();
    let config = snapshot.plumbing();
    if config.string("extensions.partialClone").is_some() {
        return Ok(true);
    }
    for section in config.sections_by_name("remote").into_iter().flatten() {
        if section.header().subsection_name().is_none() {
            continue;
        }
        for entry in entries(&section).map_err(Error::Unsupported)? {
            let value = entry.value.as_ref().map(|value| value.as_bstr());
            if entry.key == "partialclonefilter"
                || (entry.key == "promisor" && git_bool(value) == Some(true))
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Write the tree of `leaves`, the deepest trees first, and return its id.
///
/// The order of an index is that of trees, which compare a directory as if its name ended with a
/// slash, so each tree gets its entries in order, and is complete once a path is not below it.
fn write_leaves(repo: &gix::Repository, leaves: &[Leaf<'_>]) -> Result<gix::ObjectId, Error> {
    let mut root = gix::objs::Tree::empty();
    // The directories that the last path is in, from the root on, each with the length of its path
    // including the slash. Kept here rather than in the calls of a function, since a path may have
    // more components than a stack has room for.
    let mut open: Vec<(usize, gix::objs::Tree)> = Vec::new();
    let mut last = BStr::new("");
    for leaf in leaves {
        while let Some((end, _)) = open.last()
            && !leaf.path.starts_with(&last[..*end])
        {
            close(repo, last, &mut open, &mut root)?;
        }
        let start = open.last().map_or(0, |(end, _)| *end);
        for slash in leaf.path[start..].find_iter("/") {
            open.push((start + slash + 1, gix::objs::Tree::empty()));
        }
        last = leaf.path;
        if let Some((kind, oid)) = leaf.entry {
            let (start, tree) = match open.last_mut() {
                Some((end, tree)) => (*end, tree),
                None => (0, &mut root),
            };
            tree.entries.push(Entry {
                mode: kind.into(),
                filename: BString::from(&leaf.path[start..]),
                oid,
            });
        }
    }
    while !open.is_empty() {
        close(repo, last, &mut open, &mut root)?;
    }
    write(repo, &root)
}

/// Write the last tree of `open`, which is a directory above `path`, and add it to the one above.
fn close(
    repo: &gix::Repository,
    path: &BStr,
    open: &mut Vec<(usize, gix::objs::Tree)>,
    root: &mut gix::objs::Tree,
) -> Result<(), Error> {
    let Some((end, tree)) = open.pop() else {
        return Ok(());
    };
    // A directory with nothing but intent-to-add entries is left out.
    if tree.entries.is_empty() {
        return Ok(());
    }
    let oid = write(repo, &tree)?;
    let (start, parent) = match open.last_mut() {
        Some((end, tree)) => (*end, tree),
        None => (0, root),
    };
    parent.entries.push(Entry {
        mode: EntryKind::Tree.into(),
        filename: BString::from(&path[start..end - 1]),
        oid,
    });
    Ok(())
}

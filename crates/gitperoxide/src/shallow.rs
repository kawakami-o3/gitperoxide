//! The boundary of a shallow repository: the commits whose parents do not count, as they may be
//! missing.

use std::collections::BTreeSet;
use std::path::Path;

use gix::ObjectId;
use gix::bstr::ByteSlice;
use gix::objs::{Data, Find};

use crate::ref_update::BoxError;

/// The commits at the boundary. There are none if the repository is not shallow.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Boundary(BTreeSet<ObjectId>);

impl Boundary {
    /// Read the boundary of `repo` from its file.
    ///
    /// [`gix::Repository::shallow_commits()`] only reads the file again if its time is later than
    /// before, so it may give an old boundary after a change.
    pub(crate) fn read(repo: &gix::Repository) -> Result<Boundary, BoxError> {
        Boundary::read_file(&repo.shallow_file()?)
    }

    pub(crate) fn read_file(path: &Path) -> Result<Boundary, BoxError> {
        let text = match std::fs::read(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Boundary::default());
            }
            Err(err) => return Err(err.into()),
        };
        let ids = text
            .lines()
            .map(ObjectId::from_hex)
            .collect::<Result<_, _>>()
            .map_err(|_| "a line of the file `shallow` is not an object id")?;
        Ok(Boundary(ids))
    }

    /// The boundary as gix knows it, for what has to agree with other places where gix uses it.
    pub(crate) fn known_to_gix(repo: &gix::Repository) -> Result<Boundary, BoxError> {
        let commits = repo.shallow_commits()?;
        Ok(Boundary(
            commits.iter().flat_map(|all| all.iter().copied()).collect(),
        ))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn contains(&self, id: &gix::oid) -> bool {
        self.0.contains(id)
    }
}

/// The objects of a repository, where the commits at the boundary have no parents.
///
/// A walk through history with this stops at the boundary. It must not use the commit-graph, which
/// has the parents.
#[derive(Clone, Copy)]
pub(crate) struct Cut<'a> {
    pub(crate) repo: &'a gix::Repository,
    pub(crate) boundary: &'a Boundary,
}

impl Find for Cut<'_> {
    fn try_find<'a>(
        &self,
        id: &gix::oid,
        buffer: &'a mut Vec<u8>,
    ) -> gix::Result<Option<Data<'a>>> {
        if !self.boundary.contains(id) {
            return self.repo.objects.try_find(id, buffer);
        }
        let Some(found) = self.repo.objects.try_find(id, buffer)? else {
            return Ok(None);
        };
        let (kind, object_hash) = (found.kind, found.object_hash);
        let data = if kind.is_commit() {
            without_parents(found.data)
        } else {
            found.data.to_owned()
        };
        *buffer = data;
        Ok(Some(Data {
            kind,
            object_hash,
            data: buffer,
        }))
    }
}

/// The data of a commit less the lines of its parents, which follow the one of its tree.
fn without_parents(commit: &[u8]) -> Vec<u8> {
    let mut kept = Vec::with_capacity(commit.len());
    let mut lines = commit.split_inclusive(|byte| *byte == b'\n').peekable();
    kept.extend(lines.next().into_iter().flatten());
    while lines.next_if(|line| line.starts_with(b"parent ")).is_some() {}
    kept.extend(lines.flatten());
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_parents_are_left_out() {
        let text = "tree 1\nparent 2\nparent 3\nauthor a\n\nparent of all\nparent 4\n";
        let cut = "tree 1\nauthor a\n\nparent of all\nparent 4\n";
        assert_eq!(without_parents(text.as_bytes()), cut.as_bytes());
        assert_eq!(without_parents(cut.as_bytes()), cut.as_bytes());
        assert_eq!(without_parents(b""), b"");
    }
}

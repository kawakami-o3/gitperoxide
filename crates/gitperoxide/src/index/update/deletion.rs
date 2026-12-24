//! Removing entries together with their files.
//!
//! The files are deleted once the index was written, so that whatever fails before leaves both as
//! they were, and a file that cannot be deleted is an untracked one.

use gix::bstr::{BStr, BString, ByteSlice};
use gix::index::entry::{Flags, Mode, Stat};

use super::super::entries::{Item, check_marks};
use super::super::names::{self, parents};
use super::super::worktree::{Found, Kind, at};
use super::super::{Error, PathError};
use super::{Purpose, Update};
use crate::checkout::engine::{self, is_absent, is_reparse_point};

/// A file to delete.
pub(super) struct Deletion {
    path: BString,
    /// What was there when its entry was removed, if anything.
    found: Option<Found>,
}

impl Update<'_> {
    /// Remove the entries of `path`, and note its file to be deleted.
    pub(super) fn remove_file(&mut self, path: &BStr) -> Result<(), Error> {
        self.worktree.check_root()?;
        let path = self.entry_name(path)?;
        let path = path.as_bstr();
        let mut is_link = false;
        for item in self.entries.at(path) {
            check_marks(path, item, false)?;
            is_link |= item.mode == Mode::SYMLINK;
        }
        if self.entries.is_submodule(path) {
            return Err(Error::Unsupported(format!(
                "deleting the submodule '{path}'; its entry alone can be removed"
            )));
        }
        let other = self
            .folded
            .as_ref()
            .and_then(|folded| folded.other_file(path, &self.entries));
        if let Some(other) = other {
            return Err(Error::Unsupported(format!(
                "deleting '{path}' where the index also has '{other}', which the filesystem \
                 takes for the same name"
            )));
        }
        // Before anything is looked up or deleted at such a path.
        self.rules.check(path, is_link)?;

        let found = self.find_file(path)?;
        if let Some(found) = found.as_ref().filter(|_| !self.discard_changes) {
            self.check_unmodified(path, found)?;
        }
        self.note_attributes(path);
        self.entries.remove(path);
        self.deletions.retain(|deletion| deletion.path != path);
        self.deletions.push(Deletion {
            path: path.to_owned(),
            found,
        });
        Ok(())
    }

    /// The path of the entry that is given as `path`: as it is, or else composed.
    pub(super) fn entry_name(&self, path: &BStr) -> Result<BString, Error> {
        if self.entries.contains(path) {
            return Ok(path.to_owned());
        }
        let path = names::composed(path, self.worktree.precompose()).into_owned();
        if !self.entries.contains(path.as_bstr()) {
            return Err(Error::NotInIndex(path));
        }
        Ok(path)
    }

    /// What is at `path`, unless it is a directory or is found through a link.
    fn find_file(&self, path: &BStr) -> Result<Option<Found>, Error> {
        let mut link = None;
        for dir in parents(path) {
            match std::fs::symlink_metadata(self.worktree.path(dir)?) {
                Ok(metadata) if metadata.is_symlink() || is_reparse_point(&metadata) => {
                    link = Some(dir);
                    break;
                }
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => return Ok(None),
                Err(err) if is_absent(&err) => return Ok(None),
                Err(err) => return Err(at(path)(err)),
            }
        }
        let Some(found) = self.worktree.lstat(path)? else {
            return Ok(None);
        };
        if let Some(parent) = link {
            return Err(Error::Beyond {
                path: path.to_owned(),
                parent: parent.to_owned(),
            });
        }
        let what = match found.kind {
            Kind::Directory => "a directory",
            Kind::Other if !cfg!(unix) => "a reparse point",
            _ => return Ok(Some(found)),
        };
        Err(Error::Unsupported(format!(
            "deleting '{path}', which is {what} now; its entry alone can be removed"
        )))
    }

    /// Fail if deleting `found` loses anything that is not in `HEAD`, or for an unmerged path, not
    /// in one of its entries.
    fn check_unmodified(&mut self, path: &BStr, found: &Found) -> Result<(), Error> {
        let local_changes = || Error::LocalChanges(path.to_owned());
        if let Some(item) = self.entries.get(path, 0).cloned() {
            if item.flags.contains(Flags::INTENT_TO_ADD) {
                return Err(local_changes());
            }
            if !self.is_in_head(path, &item)? {
                return Err(Error::StagedChanges(path.to_owned()));
            }
        }
        let items: Vec<Item> = self.entries.at(path).cloned().collect();
        for item in &items {
            if self.is_unmodified(path, item, found, true)? {
                return Ok(());
            }
        }
        Err(local_changes())
    }

    /// Whether `found` is what `item` has, with its mode.
    ///
    /// Metadata is compared by whole seconds, and as the configuration says. With `exact`, only
    /// metadata that is the same in all respects counts instead of the content.
    pub(super) fn is_unmodified(
        &mut self,
        path: &BStr,
        item: &Item,
        found: &Found,
        exact: bool,
    ) -> Result<bool, Error> {
        if !matches!(found.kind, Kind::File | Kind::Symlink) {
            return Ok(false);
        }
        if !cfg!(unix) && self.is_same_without_mode(path, item, found, exact)? {
            return Ok(true);
        }
        let mode = self.mode_of(path, found, Some(item.mode))?;
        if mode != item.mode {
            return Ok(false);
        }
        if self.is_unchanged(item, &found.stat) && (!exact || is_exact(&item.stat, &found.stat)) {
            return Ok(true);
        }
        let data = self.content(path, found, mode, Purpose::Compare)?;
        Ok(self.blob_id(&data)? == item.id)
    }

    /// Whether the file at `path` is one to delete.
    pub(super) fn is_to_be_deleted(&self, path: &BStr) -> bool {
        self.deletions.iter().any(|deletion| {
            let other = deletion.path.as_bstr();
            other == path
                || self
                    .folded
                    .as_ref()
                    .is_some_and(|folded| folded.is_same(other, path))
        })
    }

    /// Fail if a file to delete was changed since it was compared. Filter drivers may have run for
    /// long.
    pub(super) fn check_deletions(&self) -> Result<(), Error> {
        for deletion in &self.deletions {
            self.find_unchanged(deletion)?;
        }
        Ok(())
    }

    /// Delete the files, and the directories that become empty.
    pub(super) fn delete(&self) -> Vec<PathError> {
        let mut failed = Vec::new();
        for deletion in &self.deletions {
            let path = deletion.path.as_bstr();
            if let Err(error) = self.delete_file(deletion) {
                failed.push(PathError {
                    path: path.to_owned(),
                    error,
                });
                continue;
            }
            let dirs: Vec<&BStr> = parents(path).collect();
            for dir in dirs.into_iter().rev() {
                if engine::remove_empty_directory(self.workdir, dir).is_err() {
                    break;
                }
            }
        }
        failed
    }

    fn delete_file(&self, deletion: &Deletion) -> std::io::Result<()> {
        let found = self.find_unchanged(deletion).map_err(|err| match err {
            Error::Worktree { source, .. } => source,
            err => std::io::Error::other(err),
        })?;
        if found.is_none() {
            return Ok(());
        }
        match engine::remove_file(self.workdir, deletion.path.as_bstr()) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    /// What is at the path of `deletion`, which must be what was there before, or nothing.
    fn find_unchanged(&self, deletion: &Deletion) -> Result<Option<Found>, Error> {
        let path = deletion.path.as_bstr();
        let Some(now) = self.find_file(path)? else {
            return Ok(None);
        };
        match &deletion.found {
            Some(found) if found.kind == now.kind && found.stat == now.stat => Ok(Some(now)),
            _ => Err(at(path)(std::io::Error::other(
                "it was changed during the update",
            ))),
        }
    }
}

/// Whether metadata proves that a file was not written between `recorded` and `found`.
///
/// It does not on a filesystem that keeps whole seconds only, nor off Unix, where the index has no
/// time of the last change of the metadata: a program can set the modification time back.
pub(super) fn is_exact(recorded: &Stat, found: &Stat) -> bool {
    cfg!(unix) && recorded == found && (found.mtime.nsecs != 0 || found.ctime.nsecs != 0)
}

#[cfg(test)]
mod tests {
    use gix::index::entry::stat::Time;

    use super::*;

    #[test]
    fn metadata_proves_only_what_it_can_tell() {
        let stat = |secs, nsecs| Stat {
            mtime: Time { secs, nsecs },
            ctime: Time { secs, nsecs },
            size: 1,
            ..Stat::default()
        };
        assert_eq!(is_exact(&stat(5, 1), &stat(5, 1)), cfg!(unix));
        assert!(!is_exact(&stat(5, 1), &stat(5, 2)));
        assert!(!is_exact(&stat(5, 0), &stat(5, 0)));
    }
}

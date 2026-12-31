//! The entries of an index while it is updated.

use std::collections::BTreeMap;
use std::ops::Bound;

use gix::bstr::{BStr, BString, ByteSlice};
use gix::index::entry::{Flags, Mode, Stat};

use super::Error;

/// An entry without its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Item {
    pub(super) stat: Stat,
    pub(super) id: gix::ObjectId,
    pub(super) flags: Flags,
    pub(super) mode: Mode,
}

impl From<&gix::index::Entry> for Item {
    fn from(entry: &gix::index::Entry) -> Self {
        Item {
            stat: entry.stat,
            id: entry.id,
            // The length of the path is found out again when the entry is written.
            flags: entry.flags - Flags::PATH_LEN,
            mode: entry.mode,
        }
    }
}

/// The entries by path and stage, which is the order of an index.
#[derive(PartialEq, Eq)]
pub(super) struct Entries(BTreeMap<(BString, u32), Item>);

impl Entries {
    pub(super) fn new(index: &gix::index::State) -> Entries {
        Entries(
            index
                .entries()
                .iter()
                .map(|entry| {
                    let key = (entry.path(index).to_owned(), entry.stage_raw());
                    (key, Item::from(entry))
                })
                .collect(),
        )
    }

    /// An index with the entries for which `select` holds.
    pub(super) fn select(
        &self,
        object_hash: gix::hash::Kind,
        select: impl Fn(&BStr, &Item) -> bool,
    ) -> gix::index::State {
        let mut out = gix::index::State::new(object_hash);
        for ((path, _), item) in &self.0 {
            if select(path.as_bstr(), item) {
                out.dangerously_push_entry(
                    item.stat,
                    item.id,
                    item.flags,
                    item.mode,
                    path.as_bstr(),
                );
            }
        }
        out
    }

    /// The paths, those with several stages several times.
    pub(super) fn paths(&self) -> impl Iterator<Item = &BStr> {
        self.0.keys().map(|(path, _)| path.as_bstr())
    }

    pub(super) fn get(&self, path: &BStr, stage: u32) -> Option<&Item> {
        self.0.get(&(path.to_owned(), stage))
    }

    /// The merged entries.
    pub(super) fn merged(&self) -> impl Iterator<Item = (&BStr, &Item)> {
        self.0
            .iter()
            .filter(|((_, stage), _)| *stage == 0)
            .map(|((path, _), item)| (path.as_bstr(), item))
    }

    /// The merged entries.
    pub(super) fn merged_mut(&mut self) -> impl Iterator<Item = (&BStr, &mut Item)> {
        self.0
            .iter_mut()
            .filter(|((_, stage), _)| *stage == 0)
            .map(|((path, _), item)| (path.as_bstr(), item))
    }

    /// The entries at `path`, whatever their stage.
    pub(super) fn at<'a>(&'a self, path: &BStr) -> impl Iterator<Item = &'a Item> + use<'a> {
        self.0
            .range((path.to_owned(), 0)..=(path.to_owned(), 3))
            .map(|(_, item)| item)
    }

    pub(super) fn contains(&self, path: &BStr) -> bool {
        self.at(path).next().is_some()
    }

    pub(super) fn is_submodule(&self, path: &BStr) -> bool {
        self.at(path).any(|item| item.mode == Mode::COMMIT)
    }

    /// The entry whose mode git goes by at `path`: the merged one, else stage 2, 1 or 3.
    pub(super) fn prior(&self, path: &BStr) -> Option<&Item> {
        [0, 2, 1, 3]
            .into_iter()
            .find_map(|stage| self.get(path, stage))
    }

    fn below(&self, dir: &BStr) -> impl Iterator<Item = (&(BString, u32), &Item)> {
        let mut prefix = dir.to_owned();
        prefix.push(b'/');
        self.0
            .range((Bound::Included((prefix.clone(), 0)), Bound::Unbounded))
            .take_while(move |((path, _), _)| path.starts_with(&prefix))
    }

    /// Whether there are entries in the directory `dir`.
    pub(super) fn has_below(&self, dir: &BStr) -> bool {
        self.below(dir).next().is_some()
    }

    /// Whether there are entries in the directory `dir`, all of them marked skip-worktree.
    pub(super) fn has_only_skipped_below(&self, dir: &BStr) -> bool {
        self.has_below(dir)
            && self
                .below(dir)
                .all(|(_, item)| item.flags.contains(Flags::SKIP_WORKTREE))
    }

    /// The entries that a merged entry at `path` replaces or leaves no room for: those at `path`,
    /// merged files at its parents, and what is below it, only the merged ones unless
    /// `unmerged_below`.
    ///
    /// Fails if one of them is marked assume-unchanged or skip-worktree.
    pub(super) fn replaced_by(
        &self,
        path: &BStr,
        unmerged_below: bool,
    ) -> Result<Vec<(BString, u32)>, Error> {
        let mut gone = self.in_the_way(path, unmerged_below);
        gone.extend(
            (0..=3)
                .map(|stage| (path.to_owned(), stage))
                .filter(|key| self.0.contains_key(key)),
        );
        for key in &gone {
            check_marks(key.0.as_bstr(), &self.0[key], true)?;
        }
        Ok(gone)
    }

    /// The entries that a merged entry at `path` leaves no room for, as
    /// [`Entries::replaced_by`] says.
    pub(super) fn in_the_way(&self, path: &BStr, unmerged_below: bool) -> Vec<(BString, u32)> {
        let below = self
            .below(path)
            .filter(|((_, stage), _)| unmerged_below || *stage == 0)
            .map(|(key, _)| key.clone());
        let above = super::names::parents(path)
            .map(|dir| (dir.to_owned(), 0))
            .filter(|key| self.0.contains_key(key));
        below.chain(above).collect()
    }

    /// Put `item` at `path` as its merged entry, in place of the entries `replaced`
    /// ([`Entries::replaced_by`]).
    pub(super) fn put(&mut self, path: &BStr, item: Item, replaced: &[(BString, u32)]) {
        for key in replaced {
            self.0.remove(key);
        }
        self.0.insert((path.to_owned(), 0), item);
    }

    /// Remove the entries at `path`, whatever their stage.
    pub(super) fn remove(&mut self, path: &BStr) {
        for stage in 0..=3 {
            self.0.remove(&(path.to_owned(), stage));
        }
    }
}

/// Refuse to replace or remove an entry marked skip-worktree, or with `assume_unchanged`, one
/// marked so.
pub(super) fn check_marks(path: &BStr, item: &Item, assume_unchanged: bool) -> Result<(), Error> {
    let mark = if item.flags.contains(Flags::SKIP_WORKTREE) {
        "skip-worktree"
    } else if assume_unchanged && item.flags.contains(Flags::ASSUME_VALID) {
        "assume-unchanged"
    } else {
        return Ok(());
    };
    Err(Error::Unsupported(format!(
        "changing the entry '{path}', which is marked {mark}"
    )))
}

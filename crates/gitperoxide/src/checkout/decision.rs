//! The decision for one path: keep it, take the target's version, or refuse.
//!
//! The rules follow git's two-way merge (`twoway_merge` in unpack-trees.c, used by
//! `git read-tree -m -u <HEAD> <target>`) for [`Mode::Safe`], and the reset
//! (`git read-tree --reset -u <target>`) for [`Mode::Force`].

use gix::index::entry::Mode as EntryMode;

use super::{LocalChangeKind, Mode};

/// An entry of `HEAD` or of the target tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tree {
    pub id: gix::ObjectId,
    pub mode: EntryMode,
}

/// The entry of the current index, or its entries if the path is unmerged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Current {
    /// The id and mode of the stage 0 entry. Unmerged paths have none.
    pub entry: Option<Tree>,
    /// The entry is added with intent-to-add.
    pub intent_to_add: bool,
    /// The entry is marked assume-unchanged.
    pub assume_unchanged: bool,
}

impl Current {
    /// Whether the index has `other` at the path. As in git, ids and modes are compared, but an
    /// intent-to-add entry equals nothing (its id is the empty blob; a tree entry with the empty
    /// blob is refused before this matters).
    pub(crate) fn holds(&self, other: Option<Tree>) -> bool {
        !self.intent_to_add && self.entry.is_some() && self.entry == other
    }
}

/// What is in the worktree at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Worktree {
    /// The file has the content of the index entry, and its kind (with `core.fileMode`, the
    /// owner's executable bit; with `core.symlinks`, whether it is a symbolic link).
    Unchanged,
    /// The file differs from the index entry in content or kind. For an unmerged path: a file
    /// or, on Unix, a symbolic link is there.
    Modified,
    /// Nothing is at the path, and its parents are directories as far as they exist.
    Missing,
    /// For a path the index does not have: a file or symbolic link is at the path or at one of
    /// its parents.
    Untracked,
    /// A directory (not a symbolic link) is at the path, and its parents are directories.
    /// `has_files` tells whether something other than directories is in it that the checkout
    /// would lose: for a new path of the target tree, anything but the files of index entries
    /// that the checkout removes or refuses to change; for a path of the index or of `HEAD`,
    /// anything but directories.
    Directory { has_files: bool },
    /// For a path of the index or of `HEAD`: something other than a file, a directory or, on
    /// Unix, a symbolic link is at the path, or something other than a directory at one of its
    /// parents.
    Blocked,
}

/// Why a path cannot be checked out by gitperoxide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unsupported {
    /// The path of `HEAD` or the index is blocked in the worktree ([`Worktree::Blocked`]).
    Blocked,
    /// An intent-to-add entry where `HEAD` has the empty blob.
    IntentToAddWithEmptyHead,
    /// An intent-to-add entry where the target tree has the empty blob.
    IntentToAddWithEmptyTarget,
    /// An unmerged path with [`Mode::Safe`], which refuses unmerged indexes before deciding.
    Unmerged,
    /// With [`Mode::Force`], a file that the target tree has as the index has it, unchanged but
    /// touched, whose bytes differ from what git writes again with the attributes of the target:
    /// the conversion changed, or the line endings were swapped at the same size. Found once the
    /// conversions of the target are known, not by [`decide`].
    TouchedAndConvertedOtherwise,
}

/// What to do with a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    /// Keep the index entry, if any, and leave the worktree as it is.
    Keep,
    /// Take the target's entry and write its file.
    Write,
    /// Remove the index entries and the file.
    Remove,
    /// Refuse the checkout, as it would lose a local change.
    Refuse(LocalChangeKind),
    /// Refuse the checkout, as gitperoxide does not handle the state of the path.
    Unsupported(Unsupported),
}

/// Decide what happens to one path, given its entry in `HEAD` (`head`), in the index
/// (`current`), its state in the worktree, and its entry in the target tree (`target`).
pub(crate) fn decide(
    mode: Mode,
    head: Option<Tree>,
    current: Option<Current>,
    worktree: Worktree,
    target: Option<Tree>,
) -> Decision {
    if worktree == Worktree::Blocked {
        return Decision::Unsupported(Unsupported::Blocked);
    }
    if current.is_some_and(|current| current.intent_to_add) {
        let has_empty_blob = |tree: Option<Tree>| tree.is_some_and(|tree| tree.id.is_empty_blob());
        if has_empty_blob(head) {
            return Decision::Unsupported(Unsupported::IntentToAddWithEmptyHead);
        }
        if has_empty_blob(target) {
            return Decision::Unsupported(Unsupported::IntentToAddWithEmptyTarget);
        }
    }
    match mode {
        Mode::Safe => two_way_merge(head, current, worktree, target),
        Mode::Force => reset(current, worktree, target),
    }
}

fn two_way_merge(
    head: Option<Tree>,
    current: Option<Current>,
    worktree: Worktree,
    target: Option<Tree>,
) -> Decision {
    let Some(current) = current else {
        return match (head, target) {
            (Some(head), Some(target)) if head == target => Decision::Keep,
            (Some(_), Some(_)) => Decision::Refuse(LocalChangeKind::WouldOverwrite),
            // A directory without files is replaced, as git does; the files in it are lost.
            (None, Some(_)) => match worktree {
                Worktree::Missing | Worktree::Directory { has_files: false } => Decision::Write,
                Worktree::Directory { has_files: true } => lose_untracked(),
                _ => Decision::Refuse(LocalChangeKind::UntrackedWouldBeOverwritten),
            },
            // A staged deletion whose path is a directory: it is left as it is, as git does,
            // unless git would lose the files in it.
            (Some(_), None) => match worktree {
                Worktree::Missing | Worktree::Directory { has_files: false } => Decision::Keep,
                Worktree::Directory { has_files: true } => lose_untracked(),
                _ => Decision::Refuse(LocalChangeKind::UntrackedWouldBeRemoved),
            },
            (None, None) => Decision::Keep,
        };
    };
    if current.entry.is_none() {
        return Decision::Unsupported(Unsupported::Unmerged);
    }
    let keep = match (head, target) {
        (None, None) => true,
        (Some(head), Some(target)) if head == target => true,
        (_, target) => current.holds(target),
    };
    if keep {
        Decision::Keep
    } else if current.holds(head) {
        // The target changes or removes the file. A file missing from the worktree is up to
        // date; its content is never compared with the target.
        match worktree {
            Worktree::Unchanged | Worktree::Missing if target.is_some() => Decision::Write,
            Worktree::Unchanged | Worktree::Missing => Decision::Remove,
            // git says it would lose the files in the directory where the target removes the
            // path, and that the path is not up to date otherwise.
            Worktree::Directory { has_files: true } if target.is_none() => lose_untracked(),
            _ => Decision::Refuse(LocalChangeKind::NotUpToDate),
        }
    } else {
        Decision::Refuse(LocalChangeKind::WouldOverwrite)
    }
}

fn lose_untracked() -> Decision {
    Decision::Refuse(LocalChangeKind::WouldLoseUntracked)
}

/// A directory at a path of the index counts as a modification: the target's file replaces it,
/// and a removal leaves it, as git does.
fn reset(current: Option<Current>, worktree: Worktree, target: Option<Tree>) -> Decision {
    let worktree = match worktree {
        Worktree::Directory { .. } => Worktree::Modified,
        other => other,
    };
    let Some(current) = current else {
        return match target {
            Some(_) => Decision::Write,
            None => Decision::Keep,
        };
    };
    // git verifies assume-unchanged entries even when it discards local changes.
    if current.assume_unchanged && worktree == Worktree::Modified && !current.holds(target) {
        return Decision::Refuse(LocalChangeKind::NotUpToDate);
    }
    match target {
        Some(_) if current.holds(target) && worktree == Worktree::Unchanged => Decision::Keep,
        Some(_) => Decision::Write,
        None => Decision::Remove,
    }
}

/// Decide what happens to a path that `git restore` restores, given its state in the worktree and
/// its entry in what is restored (`target`). Local changes are discarded.
///
/// [`Worktree::Unchanged`] is a file that has what `target` has and the metadata that the index
/// records. A file that was only touched is written again, as with git.
pub(crate) fn restore(worktree: Worktree, target: Option<Tree>) -> Decision {
    match (target, worktree) {
        (Some(_), Worktree::Unchanged) => Decision::Keep,
        (Some(_), Worktree::Blocked) => Decision::Unsupported(Unsupported::Blocked),
        (Some(_), _) => Decision::Write,
        // Whatever is at a parent stays, and so does a directory at the path.
        (None, _) => Decision::Remove,
    }
}

#[cfg(test)]
mod tests {
    //! Named after the rows of the table of git 2.98's behaviour that the checkout follows,
    //! where a row is about a single path.

    use super::*;
    use LocalChangeKind::*;
    use Worktree::*;

    fn blob(content: &str) -> Option<Tree> {
        Some(Tree {
            id: gix::objs::compute_hash(
                gix::hash::Kind::Sha1,
                gix::objs::Kind::Blob,
                content.as_bytes(),
            )
            .expect("hashing works"),
            mode: EntryMode::FILE,
        })
    }

    fn a() -> Option<Tree> {
        blob("a\n")
    }
    fn b() -> Option<Tree> {
        blob("bb\n")
    }
    fn c() -> Option<Tree> {
        blob("ccc\n")
    }
    fn empty() -> Option<Tree> {
        blob("")
    }

    fn index(entry: Option<Tree>) -> Option<Current> {
        Some(Current {
            entry,
            intent_to_add: false,
            assume_unchanged: false,
        })
    }

    fn intent_to_add() -> Option<Current> {
        Some(Current {
            entry: empty(),
            intent_to_add: true,
            assume_unchanged: false,
        })
    }

    fn assume_unchanged(entry: Option<Tree>) -> Option<Current> {
        Some(Current {
            entry,
            intent_to_add: false,
            assume_unchanged: true,
        })
    }

    fn unmerged() -> Option<Current> {
        Some(Current {
            entry: None,
            intent_to_add: false,
            assume_unchanged: false,
        })
    }

    /// Check the decisions of both modes for (H, I, W, M).
    #[track_caller]
    fn check(
        head: Option<Tree>,
        current: Option<Current>,
        worktree: Worktree,
        target: Option<Tree>,
        safe: Decision,
        force: Decision,
    ) {
        assert_eq!(
            decide(Mode::Safe, head, current, worktree, target),
            safe,
            "safe"
        );
        assert_eq!(
            decide(Mode::Force, head, current, worktree, target),
            force,
            "force"
        );
    }

    use Decision::{Keep, Refuse, Remove, Write};

    // 1. Worktree-only modification.

    #[test]
    fn row_1a() {
        check(a(), index(a()), Modified, a(), Keep, Write);
    }

    #[test]
    fn row_1b() {
        check(a(), index(a()), Modified, c(), Refuse(NotUpToDate), Write);
    }

    #[test]
    fn row_1c() {
        check(a(), index(a()), Modified, None, Refuse(NotUpToDate), Remove);
    }

    /// The worktree has the target's content: it is not compared with the target.
    #[test]
    fn row_1d() {
        check(a(), index(a()), Modified, c(), Refuse(NotUpToDate), Write);
    }

    // 2. Worktree deletion.

    #[test]
    fn row_2a() {
        check(a(), index(a()), Missing, a(), Keep, Write);
    }

    #[test]
    fn row_2b() {
        check(a(), index(a()), Missing, c(), Write, Write);
    }

    #[test]
    fn row_2c() {
        check(a(), index(a()), Missing, None, Remove, Remove);
    }

    // 3. Staged changes, with the worktree as the index.

    #[test]
    fn row_3a() {
        check(a(), index(b()), Unchanged, b(), Keep, Keep);
    }

    #[test]
    fn row_3b() {
        check(a(), index(b()), Unchanged, a(), Keep, Write);
    }

    #[test]
    fn row_3c() {
        check(
            a(),
            index(b()),
            Unchanged,
            c(),
            Refuse(WouldOverwrite),
            Write,
        );
    }

    #[test]
    fn row_3d() {
        check(a(), None, Missing, a(), Keep, Write);
    }

    #[test]
    fn row_3e() {
        check(a(), None, Missing, c(), Refuse(WouldOverwrite), Write);
    }

    #[test]
    fn row_3f() {
        check(a(), None, Missing, None, Keep, Keep);
    }

    #[test]
    fn row_3g() {
        check(None, index(b()), Unchanged, None, Keep, Remove);
    }

    #[test]
    fn row_3h() {
        check(None, index(b()), Unchanged, b(), Keep, Keep);
    }

    #[test]
    fn row_3i() {
        check(
            None,
            index(b()),
            Unchanged,
            c(),
            Refuse(WouldOverwrite),
            Write,
        );
    }

    #[test]
    fn row_3j() {
        check(a(), None, Untracked, a(), Keep, Write);
    }

    #[test]
    fn row_3k() {
        check(a(), None, Untracked, c(), Refuse(WouldOverwrite), Write);
    }

    #[test]
    fn row_3l() {
        check(
            a(),
            None,
            Untracked,
            None,
            Refuse(UntrackedWouldBeRemoved),
            Keep,
        );
    }

    // 4. Staged changes and a further change in the worktree.

    #[test]
    fn row_4a() {
        check(a(), index(b()), Modified, b(), Keep, Write);
    }

    #[test]
    fn row_4b() {
        check(a(), index(b()), Modified, a(), Keep, Write);
    }

    #[test]
    fn row_4c() {
        check(
            a(),
            index(b()),
            Modified,
            c(),
            Refuse(WouldOverwrite),
            Write,
        );
    }

    #[test]
    fn row_4d() {
        check(a(), index(b()), Modified, a(), Keep, Write);
    }

    #[test]
    fn row_4e() {
        check(a(), index(b()), Missing, b(), Keep, Write);
    }

    #[test]
    fn row_4f() {
        check(a(), index(b()), Missing, a(), Keep, Write);
    }

    #[test]
    fn row_4g() {
        check(None, index(b()), Modified, None, Keep, Remove);
    }

    #[test]
    fn row_4h() {
        check(None, index(b()), Modified, b(), Keep, Write);
    }

    #[test]
    fn row_4i() {
        check(
            None,
            index(b()),
            Modified,
            c(),
            Refuse(WouldOverwrite),
            Write,
        );
    }

    #[test]
    fn row_4j() {
        check(None, index(b()), Missing, None, Keep, Remove);
    }

    #[test]
    fn row_4k() {
        check(
            a(),
            index(b()),
            Unchanged,
            None,
            Refuse(WouldOverwrite),
            Remove,
        );
    }

    #[test]
    fn row_4l() {
        check(
            a(),
            index(b()),
            Modified,
            None,
            Refuse(WouldOverwrite),
            Remove,
        );
    }

    // 5. Intent-to-add.

    #[test]
    fn row_5a() {
        check(None, intent_to_add(), Modified, None, Keep, Remove);
    }

    /// Even with the target's content in the worktree.
    #[test]
    fn row_5b() {
        check(
            None,
            intent_to_add(),
            Modified,
            b(),
            Refuse(WouldOverwrite),
            Write,
        );
    }

    #[test]
    fn row_5c() {
        check(
            None,
            intent_to_add(),
            Modified,
            c(),
            Refuse(WouldOverwrite),
            Write,
        );
    }

    /// git takes an intent-to-add entry as equal to the empty blob; gitperoxide does not handle
    /// that case.
    #[test]
    fn intent_to_add_where_a_tree_has_the_empty_blob() {
        let unsupported = |reason| Decision::Unsupported(reason);
        check(
            None,
            intent_to_add(),
            Modified,
            empty(),
            unsupported(Unsupported::IntentToAddWithEmptyTarget),
            unsupported(Unsupported::IntentToAddWithEmptyTarget),
        );
        for target in [empty(), c(), None] {
            check(
                empty(),
                intent_to_add(),
                Modified,
                target,
                unsupported(Unsupported::IntentToAddWithEmptyHead),
                unsupported(Unsupported::IntentToAddWithEmptyHead),
            );
        }
    }

    // 6. Stat-only and racy changes: the worktree state already accounts for the stat data,
    // so these rows reduce to rows 1 and 2.

    /// A same-size edit that the content shows (6a, 6b, 6f): the target changes the file.
    #[test]
    fn rows_6a_6b_6f() {
        check(a(), index(a()), Modified, c(), Refuse(NotUpToDate), Write);
    }

    /// An edit that keeps all stat data outside the racy window is not seen (6c, 6d, 6e).
    #[test]
    fn rows_6c_6d_6e() {
        check(a(), index(a()), Unchanged, c(), Write, Write);
        check(a(), index(a()), Unchanged, None, Remove, Remove);
        check(a(), index(a()), Unchanged, a(), Keep, Keep);
    }

    #[test]
    fn row_6g() {
        check(a(), index(a()), Modified, None, Refuse(NotUpToDate), Remove);
    }

    #[test]
    fn row_6h() {
        check(a(), index(a()), Modified, a(), Keep, Write);
    }

    /// A file that was only touched has the content of the index. git refuses it unless the
    /// index was refreshed first (6s1, 6s3); gitperoxide compares the content.
    #[test]
    fn rows_6s1_to_6s5() {
        check(a(), index(a()), Unchanged, c(), Write, Write);
        check(a(), index(a()), Unchanged, None, Remove, Remove);
        check(a(), index(a()), Unchanged, a(), Keep, Keep);
    }

    // 7. Untracked and ignored files in the way.

    #[test]
    fn rows_7a_7b_7c() {
        check(
            None,
            None,
            Untracked,
            b(),
            Refuse(UntrackedWouldBeOverwritten),
            Write,
        );
    }

    /// A directory at a new file's path: replaced if it holds no files (7i, where an ignored
    /// directory counts as holding files), refused with Safe otherwise (7d).
    #[test]
    fn rows_7d_7i() {
        let full = Directory { has_files: true };
        let empty = Directory { has_files: false };
        check(None, None, full, b(), Refuse(WouldLoseUntracked), Write);
        check(None, None, empty, b(), Write, Write);
    }

    /// A file in the way of a parent directory of a new path.
    #[test]
    fn row_7h() {
        check(
            None,
            None,
            Untracked,
            b(),
            Refuse(UntrackedWouldBeOverwritten),
            Write,
        );
    }

    // 8. Unmerged paths: refused before deciding with Safe, taken from the target with Force.

    #[test]
    fn rows_8a_8b_8d() {
        let unsupported = Decision::Unsupported(Unsupported::Unmerged);
        check(c(), unmerged(), Modified, c(), unsupported, Write);
        check(
            c(),
            unmerged(),
            Modified,
            blob("dddd\n"),
            unsupported,
            Write,
        );
    }

    #[test]
    fn row_8c() {
        let unsupported = Decision::Unsupported(Unsupported::Unmerged);
        check(c(), unmerged(), Modified, None, unsupported, Remove);
    }

    // 9. assume-unchanged: the worktree is examined as for other entries.

    #[test]
    fn row_9a() {
        check(a(), assume_unchanged(a()), Modified, a(), Keep, Write);
    }

    #[test]
    fn row_9b() {
        check(
            a(),
            assume_unchanged(a()),
            Modified,
            c(),
            Refuse(NotUpToDate),
            Refuse(NotUpToDate),
        );
    }

    #[test]
    fn row_9c() {
        check(
            a(),
            assume_unchanged(a()),
            Modified,
            None,
            Refuse(NotUpToDate),
            Refuse(NotUpToDate),
        );
    }

    /// An unchanged assume-unchanged file is taken from the target like any other.
    #[test]
    fn assume_unchanged_without_changes() {
        check(a(), assume_unchanged(a()), Unchanged, c(), Write, Write);
    }

    // 11. Paths only the index has, with Force.

    #[test]
    fn row_11a() {
        check(None, index(b()), Unchanged, None, Keep, Remove);
    }

    #[test]
    fn row_11b() {
        check(None, index(b()), Modified, None, Keep, Remove);
    }

    #[test]
    fn row_11c() {
        check(a(), index(a()), Unchanged, None, Remove, Remove);
    }

    // 12. A staged change that the target does not touch.

    #[test]
    fn row_12a() {
        check(a(), index(b()), Unchanged, a(), Keep, Write);
        check(a(), index(a()), Unchanged, c(), Write, Write);
        check(a(), index(a()), Unchanged, a(), Keep, Keep);
    }

    // Changes of the mode only (executable bit, file and symbolic link): entries are equal if
    // their ids and modes are.

    fn with_mode(tree: Option<Tree>, mode: EntryMode) -> Option<Tree> {
        tree.map(|tree| Tree { mode, ..tree })
    }

    #[test]
    fn mode_changes_are_changes() {
        for mode in [EntryMode::FILE_EXECUTABLE, EntryMode::SYMLINK] {
            let changed = with_mode(a(), mode);
            check(a(), index(a()), Unchanged, changed, Write, Write);
            check(
                a(),
                index(a()),
                Modified,
                changed,
                Refuse(NotUpToDate),
                Write,
            );
            check(changed, index(changed), Unchanged, a(), Write, Write);
            // The index already has the target's mode: a staged change that is kept.
            check(a(), index(changed), Unchanged, changed, Keep, Keep);
            check(
                a(),
                index(changed),
                Unchanged,
                c(),
                Refuse(WouldOverwrite),
                Write,
            );
            // `HEAD` and the target agree: a change of the mode in the worktree is kept.
            check(changed, index(changed), Modified, changed, Keep, Write);
        }
    }

    // Directories at paths of the index or of `HEAD`.

    #[test]
    fn directories_at_tracked_paths() {
        for has_files in [false, true] {
            let dir = Directory { has_files };
            check(a(), index(a()), dir, a(), Keep, Write);
            check(a(), index(a()), dir, c(), Refuse(NotUpToDate), Write);
            check(a(), index(b()), dir, c(), Refuse(WouldOverwrite), Write);
        }
        check(
            a(),
            index(a()),
            Directory { has_files: false },
            None,
            Refuse(NotUpToDate),
            Remove,
        );
        check(
            a(),
            index(a()),
            Directory { has_files: true },
            None,
            Refuse(WouldLoseUntracked),
            Remove,
        );
    }

    #[test]
    fn directories_at_staged_deletions() {
        let (empty, full) = (
            Directory { has_files: false },
            Directory { has_files: true },
        );
        check(a(), None, empty, None, Keep, Keep);
        check(a(), None, full, None, Refuse(WouldLoseUntracked), Keep);
        check(a(), None, full, a(), Keep, Write);
        check(a(), None, full, c(), Refuse(WouldOverwrite), Write);
    }

    // Paths that are blocked in the worktree.

    #[test]
    fn blocked_paths_are_not_supported() {
        let unsupported = Decision::Unsupported(Unsupported::Blocked);
        for (head, current, target) in [
            (a(), index(a()), a()),
            (a(), index(a()), c()),
            (a(), index(a()), None),
            (a(), None, a()),
            (a(), None, c()),
            (a(), None, None),
            (None, index(b()), None),
        ] {
            check(head, current, Blocked, target, unsupported, unsupported);
        }
        check(c(), unmerged(), Blocked, c(), unsupported, unsupported);
    }

    // Restoring files.

    #[test]
    fn restored() {
        let unsupported = Decision::Unsupported(Unsupported::Blocked);
        for (worktree, present, absent) in [
            (Unchanged, Keep, Remove),
            (Modified, Write, Remove),
            (Missing, Write, Remove),
            (Worktree::Directory { has_files: true }, Write, Remove),
            (Blocked, unsupported, Remove),
        ] {
            assert_eq!(restore(worktree, a()), present, "{worktree:?}");
            assert_eq!(restore(worktree, None), absent, "{worktree:?}");
        }
    }
}

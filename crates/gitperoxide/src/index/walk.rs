//! Finding the files that are in the worktree but not in the index, as `git add` does.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::index::entry::{Flags, Mode};
use gix::worktree::stack::state::ignore::Source;

use super::Error;
use super::entries::Entries;
use super::names::Folded;
use super::pattern::Patterns;
use super::worktree::{Worktree, at};
use crate::checkout::convert::mode_to_read_after_worktree;
use crate::checkout::engine::is_absent;

/// What [`Walk::run()`] looks at. Nothing is changed.
pub(super) struct Walk<'a> {
    pub(super) worktree: Worktree<'a>,
    pub(super) entries: &'a Entries,
    pub(super) folded: Option<&'a Folded>,
    pub(super) patterns: &'a Patterns,
    /// `core.ignoreCase`
    pub(super) ignore_case: bool,
    /// `None` to go by no ignore rules.
    pub(super) ignored: Option<gix::AttributeStack<'a>>,
    pub(super) should_interrupt: &'a AtomicBool,
}

/// What a [`Walk`] found.
pub(super) struct Walked {
    /// The files, symbolic links and repositories that the patterns select, in the order of their
    /// names, as the worktree has them.
    pub(super) found: Vec<BString>,
    /// The ignored files and directories that patterns name. What is in the directories was not
    /// looked at.
    pub(super) ignored: Vec<BString>,
    /// Which patterns matched something.
    pub(super) seen: Vec<bool>,
}

struct Directory {
    /// The name in the worktree, composed.
    name: BString,
    /// The name with which its files are in the index.
    indexed: BString,
}

/// The rules for ignored files, for [`Walk::ignored`].
pub(super) fn ignore_rules<'a>(
    repo: &'a gix::Repository,
    entries: &Entries,
) -> Result<gix::AttributeStack<'a>, Error> {
    let check = |file: &Path| {
        check_readable(file, true)
            .map_err(|err| Error::Ignore(format!("{}: {err}", file.display()).into()))
    };
    check(&repo.common_dir().join("info").join("exclude"))?;
    let global = repo
        .config_snapshot()
        .trusted_path("core.excludesFile")
        .map_err(Error::boxed(Error::Ignore))?
        .or_else(|| gix::path::env::xdg_config("ignore", &mut |name| std::env::var_os(name)));
    if let Some(global) = global {
        // git looks for it from the root of the worktree, and gix from the current directory.
        if global.is_relative() {
            return Err(Error::Unsupported(format!(
                "the relative path '{}' of the file with rules for ignored files \
                 (core.excludesFile)",
                global.display()
            )));
        }
        check(&global)?;
    }
    // git reads the `.gitignore` of the index only for entries that are not in the worktree.
    let mut index = entries.select(repo.object_hash(), |path, item| {
        path.rsplit(|&byte| byte == b'/').next() == Some(b".gitignore")
            && item.flags.contains(Flags::SKIP_WORKTREE)
    });
    let workdir = repo.workdir().ok_or(Error::NoWorktree)?;
    for (entry, path) in index.entries_mut_with_paths() {
        entry.mode = mode_to_read_after_worktree(workdir, path, entry.mode)?;
    }
    repo.excludes(&index, None, Source::WorktreeThenIdMappingIfNotSkipped)
        .map_err(Error::boxed(Error::Ignore))
}

/// Fail if `file` is a file that cannot be opened. gix goes on as if it did not exist where opening
/// it fails on Windows, and would take ignored files for new ones.
fn check_readable(file: &Path, follow_links: bool) -> std::io::Result<()> {
    let metadata = if follow_links {
        std::fs::metadata(file)
    } else {
        std::fs::symlink_metadata(file)
    };
    match metadata {
        Ok(metadata) if metadata.is_file() => {
            std::fs::File::open(file)?;
        }
        Ok(_) => {}
        Err(err) if is_absent(&err) => {}
        Err(err) => return Err(err),
    }
    Ok(())
}

impl Walk<'_> {
    pub(super) fn run(mut self) -> Result<Walked, Error> {
        let mut out = Walked {
            found: Vec::new(),
            ignored: Vec::new(),
            seen: self.patterns.unseen(),
        };
        let mut directories = vec![Directory {
            name: BString::default(),
            indexed: BString::default(),
        }];
        while let Some(directory) = directories.pop() {
            if self.should_interrupt.load(Ordering::Relaxed) {
                return Err(Error::Interrupted);
            }
            self.read(&directory, &mut directories, &mut out)?;
        }
        out.found.sort();
        out.ignored.sort();
        Ok(out)
    }

    fn read(
        &mut self,
        directory: &Directory,
        directories: &mut Vec<Directory>,
        out: &mut Walked,
    ) -> Result<(), Error> {
        let failed = at(directory.name.as_bstr());
        if self.ignored.is_some() {
            let rules = join(directory.name.as_bstr(), b".gitignore".as_bstr());
            // git does not follow a `.gitignore` that is a symbolic link.
            check_readable(&self.worktree.path(rules.as_bstr())?, false)
                .map_err(at(rules.as_bstr()))?;
        }
        let path = self.worktree.path(directory.name.as_bstr())?;
        for item in std::fs::read_dir(path).map_err(&failed)? {
            let item = item.map_err(&failed)?;
            let name = gix::path::os_string_into_bstring(item.file_name())
                .map_err(|err| failed(std::io::Error::other(err)))?;
            let name = self.worktree.composed(name.as_bstr());
            if name == ".git" || (self.ignore_case && name.eq_ignore_ascii_case(b".git")) {
                continue;
            }
            let indexed = join(directory.indexed.as_bstr(), name.as_bstr());
            let name = join(directory.name.as_bstr(), name.as_bstr());
            let kind = item.file_type().map_err(at(name.as_bstr()))?;
            if leads_elsewhere(&item).map_err(at(name.as_bstr()))? {
                self.check_link(name.as_bstr(), indexed.as_bstr(), out)?;
            } else if kind.is_dir() {
                directories.extend(self.directory(name, indexed, out)?);
            } else {
                let can_be_added = kind.is_file() || kind.is_symlink();
                self.file(name, indexed.as_bstr(), can_be_added, out)?;
            }
        }
        Ok(())
    }

    /// Look at the file `name`, which would be `indexed` in the index.
    fn file(
        &mut self,
        name: BString,
        indexed: &BStr,
        can_be_added: bool,
        out: &mut Walked,
    ) -> Result<(), Error> {
        let expected = self.worktree.composed(indexed);
        let matches = self.patterns.match_any(name.as_bstr(), false)
            || self.patterns.match_any(expected.as_bstr(), false);
        let known = match self.folded {
            Some(folded) => match folded.file(indexed, self.entries) {
                Err(_) if !matches => return Ok(()),
                known => known?,
            },
            None => self.entries.contains(indexed).then(|| indexed.to_owned()),
        };
        if let Some(known) = known {
            return self.check_spelling(name.as_bstr(), known.as_bstr(), false);
        }
        if !matches {
            return Ok(());
        }
        if self.patterns.exclude(name.as_bstr(), false)
            || self.patterns.exclude(expected.as_bstr(), false)
        {
            self.patterns.note(name.as_bstr(), false, &mut out.seen);
            return Ok(());
        }
        if self.is_ignored(name.as_bstr(), Mode::FILE)? {
            self.note_ignored(name, false, out);
            return Ok(());
        }
        if !can_be_added {
            return Ok(());
        }
        if !self.patterns.select(name.as_bstr(), false)
            || !self.patterns.select(expected.as_bstr(), false)
        {
            return Err(spelled_differently(name.as_bstr(), expected.as_bstr()));
        }
        self.patterns.note(name.as_bstr(), false, &mut out.seen);
        out.found.push(name);
        Ok(())
    }

    /// Look at the directory `name`, which would be `indexed` in the index, and return it if what
    /// is in it is to be looked at.
    fn directory(
        &mut self,
        name: BString,
        indexed: BString,
        out: &mut Walked,
    ) -> Result<Option<Directory>, Error> {
        let known = match self.folded {
            Some(folded) => match folded.directory(indexed.as_bstr(), self.entries) {
                Err(_) if !self.patterns.reach_below(name.as_bstr()) => return Ok(None),
                known => known?,
            },
            None => (self.entries.has_below(indexed.as_bstr())
                || self.entries.is_submodule(indexed.as_bstr()))
            .then(|| indexed.clone()),
        };
        let expected = self
            .worktree
            .composed(known.as_ref().unwrap_or(&indexed).as_bstr());
        if !self.reaches_below(name.as_bstr(), expected.as_bstr(), out) {
            return Ok(None);
        }
        if let Some(known) = &known
            && self.entries.is_submodule(known.as_bstr())
        {
            self.check_spelling(name.as_bstr(), known.as_bstr(), true)?;
            return Ok(None);
        }
        // Also if the index has files in it.
        if self.is_ignored(name.as_bstr(), Mode::DIR)? {
            self.note_ignored(name, true, out);
            return Ok(None);
        }
        if let Some(known) = known {
            if expected != name
                && self
                    .worktree
                    .is_same_file(name.as_bstr(), known.as_bstr())?
                    != Some(true)
            {
                return Err(not_the_same(name.as_bstr(), known.as_bstr()));
            }
            if !self.entries.has_only_skipped_below(known.as_bstr()) {
                self.patterns.note_entered(name.as_bstr(), &mut out.seen);
            }
            return Ok(Some(Directory {
                name,
                indexed: known,
            }));
        }
        if self.worktree.is_repository(name.as_bstr())? {
            // `sub/*` matches the repository `sub`, and `sub/x` does not.
            let mut whole = name.clone();
            whole.push(b'/');
            self.patterns.note(whole.as_bstr(), true, &mut out.seen);
            if self.patterns.select(whole.as_bstr(), true) {
                out.found.push(name);
            }
            return Ok(None);
        }
        self.patterns.note_entered(name.as_bstr(), &mut out.seen);
        Ok(Some(Directory { name, indexed }))
    }

    /// Whether patterns may select something below the directory `name`, or `expected` in the
    /// index.
    fn reaches_below(&self, name: &BStr, expected: &BStr, out: &mut Walked) -> bool {
        if !self.patterns.reach_below(name) && !self.patterns.reach_below(expected) {
            return false;
        }
        if self.patterns.exclude_below(name) || self.patterns.exclude_below(expected) {
            self.patterns.note_below(name, &mut out.seen);
            return false;
        }
        true
    }

    /// Refuse the symbolic link to a directory, or the junction, `name` on Windows if patterns
    /// may select something below it, unless the index has it as a link. Git adds a symbolic
    /// link and looks into a junction, and which of them it is cannot be told here.
    fn check_link(&mut self, name: &BStr, indexed: &BStr, out: &mut Walked) -> Result<(), Error> {
        if self.entries.contains(indexed)
            || !self.reaches_below(name, indexed, out)
            || self.is_ignored(name, Mode::DIR)?
            || self.is_ignored(name, Mode::FILE)?
        {
            return Ok(());
        }
        Err(Error::Unsupported(format!(
            "'{name}', which is a symbolic link to a directory, or a junction"
        )))
    }

    /// Fail if the patterns take `name`, which the index has as `known`, for something else than
    /// the entry, or if it is something else.
    fn check_spelling(&self, name: &BStr, known: &BStr, is_dir: bool) -> Result<(), Error> {
        let expected = self.worktree.composed(known);
        if expected == name {
            return Ok(());
        }
        let selected = self.patterns.select(expected.as_bstr(), is_dir);
        if !selected && !self.patterns.select(name, is_dir) {
            return Ok(());
        }
        if !selected {
            return Err(spelled_differently(name, expected.as_bstr()));
        }
        if self.worktree.is_same_file(name, known)? != Some(true) {
            return Err(not_the_same(name, known));
        }
        Ok(())
    }

    fn is_ignored(&mut self, name: &BStr, mode: Mode) -> Result<bool, Error> {
        let Some(ignored) = &mut self.ignored else {
            return Ok(false);
        };
        Ok(ignored
            .at_entry(name, Some(mode))
            .map_err(Error::boxed(Error::Ignore))?
            .is_excluded())
    }

    fn note_ignored(&self, name: BString, is_dir: bool, out: &mut Walked) {
        if self.patterns.exclude(name.as_bstr(), is_dir) {
            self.patterns.note(name.as_bstr(), is_dir, &mut out.seen);
        } else if self
            .patterns
            .named()
            .any(|(_, named)| named.names(name.as_bstr()))
        {
            out.ignored.push(name);
        }
    }
}

fn spelled_differently(name: &BStr, expected: &BStr) -> Error {
    Error::Unsupported(format!(
        "'{name}', which would be '{expected}' in the index, where a pattern matches only one of \
         the names"
    ))
}

fn not_the_same(name: &BStr, known: &BStr) -> Error {
    Error::Unsupported(format!(
        "'{name}' where the index has '{known}', which is not the same file though \
         core.ignoreCase is set"
    ))
}

fn join(dir: &BStr, name: &BStr) -> BString {
    let mut out = dir.to_owned();
    if !out.is_empty() {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

/// Whether `item` is a symbolic link to a directory, a junction or another reparse point that
/// stands for a directory.
#[cfg(windows)]
fn leads_elsewhere(item: &std::fs::DirEntry) -> std::io::Result<bool> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    let metadata = item.metadata()?;
    Ok(crate::checkout::engine::is_reparse_point(&metadata)
        && metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0)
}

#[cfg(not(windows))]
fn leads_elsewhere(_item: &std::fs::DirEntry) -> std::io::Result<bool> {
    Ok(false)
}

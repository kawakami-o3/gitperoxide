//! The names of index entries: which are valid, and which are names of the same file.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::validate::path::component;

use super::Error;
use super::entries::Entries;

/// The checks that git's `verify_path()` makes with the settings of a repository.
#[derive(Clone, Copy)]
pub(super) struct Rules(component::Options);

impl Rules {
    pub(super) fn new(repo: &gix::Repository) -> Rules {
        let config = repo.config_snapshot();
        Rules(component::Options {
            // Git refuses names such as `aux` or `a:b` only on Windows.
            protect_windows: cfg!(windows),
            protect_hfs: config
                .boolean("core.protectHFS")
                .unwrap_or(cfg!(target_os = "macos")),
            protect_ntfs: config.boolean("core.protectNTFS").unwrap_or(true),
        })
    }

    /// Refuse `path` if it must not be in an index. `symlink` tells whether it is a symbolic
    /// link, which must not be named `.gitmodules`.
    pub(super) fn check(self, path: &BStr, symlink: bool) -> Result<(), Error> {
        let invalid = |source: Box<dyn std::error::Error + Send + Sync>| Error::InvalidPath {
            path: path.to_owned(),
            source,
        };
        // The name of an entry ends at its first NUL in an index file.
        if path.contains(&0) {
            return Err(invalid("a path must not contain NUL".into()));
        }
        // git refuses `.gitmodules` as a directory above a symbolic link too.
        let mode = symlink.then_some(component::Mode::Symlink);
        for name in path.split_str("/") {
            gix::validate::path::component(name.as_bstr(), mode, self.0)
                .map_err(|err| invalid(err.into()))?;
            if !self.0.protect_ntfs || !name.contains(&b'\\') {
                continue;
            }
            // NTFS takes a backslash for a separator, so git looks for `.git` after it too, and
            // accepts everything else.
            for part in name.split_str("\\") {
                if let Err(
                    err @ (component::Error::DotGitDir | component::Error::SymlinkedGitModules),
                ) = gix::validate::path::component(part.as_bstr(), mode, self.0)
                {
                    return Err(invalid(err.into()));
                }
            }
        }
        Ok(())
    }
}

/// The directories above `path`, from the root on.
pub(super) fn parents(path: &BStr) -> impl Iterator<Item = &BStr> {
    path.find_iter("/").map(move |end| path[..end].as_bstr())
}

/// `path` with composed characters where git composes those it reads, which is on macOS with
/// `core.precomposeUnicode`.
pub(super) fn composed(path: &BStr, precompose: bool) -> Cow<'_, BStr> {
    if cfg!(target_vendor = "apple") && precompose {
        gix::utils::str::precompose_bstr(path.into())
    } else {
        path.into()
    }
}

/// The names of an index by a form that is the same for all names of one file: lowercase with
/// `core.ignoreCase`, where case is that of ASCII, as for git, and composed with
/// `core.precomposeUnicode`. Names whose entries were removed stay, so what is found has to be
/// looked up in the entries.
pub(super) struct Folded {
    ignore_case: bool,
    precompose: bool,
    /// The paths of entries.
    files: HashMap<Vec<u8>, BTreeSet<BString>>,
    /// The directories of entries, and submodules.
    dirs: HashMap<Vec<u8>, BTreeSet<BString>>,
}

impl Folded {
    /// The names in `entries`, or `None` if there is one name only for each file.
    pub(super) fn new(entries: &Entries, ignore_case: bool, precompose: bool) -> Option<Folded> {
        let precompose = precompose && cfg!(target_vendor = "apple");
        if !ignore_case && !precompose {
            return None;
        }
        let mut out = Folded {
            ignore_case,
            precompose,
            files: HashMap::new(),
            dirs: HashMap::new(),
        };
        for path in entries.paths() {
            out.insert(path, entries.is_submodule(path));
        }
        Some(out)
    }

    fn key(&self, name: &BStr) -> Vec<u8> {
        let mut key: Vec<u8> = composed(name, self.precompose).into_owned().into();
        if self.ignore_case {
            key.make_ascii_lowercase();
        }
        key
    }

    /// The directory or submodule `name` as the index has it, if it does.
    pub(super) fn directory(
        &self,
        name: &BStr,
        entries: &Entries,
    ) -> Result<Option<BString>, Error> {
        let exists = |name: &BStr| entries.has_below(name) || entries.is_submodule(name);
        if exists(name) {
            return Ok(Some(name.to_owned()));
        }
        self.only(&self.dirs, name, exists)
    }

    /// The path `name` of an entry as the index has it, if it does.
    pub(super) fn file(&self, name: &BStr, entries: &Entries) -> Result<Option<BString>, Error> {
        if entries.contains(name) {
            return Ok(Some(name.to_owned()));
        }
        self.only(&self.files, name, |name| entries.contains(name))
    }

    /// The path of an entry for the same file as the entry `path`, but for that one.
    pub(super) fn other_file<'a>(
        &'a self,
        path: &'a BStr,
        entries: &'a Entries,
    ) -> Option<&'a BStr> {
        self.others(&self.files, path, |name| entries.contains(name))
            .next()
    }

    /// Whether the filesystem takes `one` and `other` for the same name.
    pub(super) fn is_same(&self, one: &BStr, other: &BStr) -> bool {
        self.key(one) == self.key(other)
    }

    pub(super) fn insert(&mut self, path: &BStr, submodule: bool) {
        let add = |names: &mut HashMap<Vec<u8>, BTreeSet<BString>>, key, name: &BStr| {
            let names = names.entry(key).or_default();
            if !names.contains(name) {
                names.insert(name.to_owned());
            }
        };
        let key = self.key(path);
        // The composed form has a `/` where the name has one.
        for (dir, key) in parents(path).zip(parents(key.as_bstr())) {
            add(&mut self.dirs, key.to_vec(), dir);
        }
        if submodule {
            add(&mut self.dirs, key.clone(), path);
        }
        add(&mut self.files, key, path);
    }

    /// The name under which to store the file `path`: directories, then the whole path, are
    /// written as the index has them. Git does so for case only, and with a composed name next to
    /// one that is not, has two entries for one file.
    ///
    /// Refused are names that the index has in several other forms, where git's choice depends on
    /// the order of a hash table, and a file and a directory with names for the same file, which
    /// git puts into the index together though such a filesystem cannot hold both.
    pub(super) fn find(&self, path: &BStr, entries: &Entries) -> Result<BString, Error> {
        let is_dir = |name: &BStr| entries.has_below(name) || entries.is_submodule(name);
        let is_file = |name: &BStr| entries.contains(name) && !entries.is_submodule(name);
        let clash = |name: &BStr, other: &BStr| {
            Error::Unsupported(format!(
                "'{name}' where the index has '{other}', one a file and the other a directory, \
                 which the filesystem takes for the same name"
            ))
        };
        let mut out = BString::default();
        for dir in parents(path) {
            let start = out.len();
            if start > 0 {
                out.push(b'/');
            }
            let from = dir.rfind_byte(b'/').map_or(0, |slash| slash + 1);
            out.extend_from_slice(&dir[from..]);
            if is_dir(out.as_bstr()) {
                continue;
            }
            match self.only(&self.dirs, out.as_bstr(), is_dir)? {
                Some(name) => out = name,
                None => {
                    if let Some(file) = self.others(&self.files, out.as_bstr(), is_file).next() {
                        return Err(clash(path, file));
                    }
                }
            }
        }
        if !out.is_empty() {
            out.push(b'/');
        }
        let from = path.rfind_byte(b'/').map_or(0, |slash| slash + 1);
        out.extend_from_slice(&path[from..]);
        if let Some(name) = self.file(out.as_bstr(), entries)? {
            return Ok(name);
        }
        if let Some(dir) = self.others(&self.dirs, out.as_bstr(), is_dir).next() {
            return Err(clash(path, dir));
        }
        Ok(out)
    }

    /// The names of the same file as `name`, but for `name` itself, for which `exists` holds.
    fn others<'a, F: Fn(&BStr) -> bool + 'a>(
        &self,
        names: &'a HashMap<Vec<u8>, BTreeSet<BString>>,
        name: &'a BStr,
        exists: F,
    ) -> impl Iterator<Item = &'a BStr> + use<'a, F> {
        names
            .get(&self.key(name))
            .into_iter()
            .flatten()
            .map(|other| other.as_bstr())
            .filter(move |other| *other != name && exists(other))
    }

    /// The only one of [`Folded::others`], if there is one.
    fn only(
        &self,
        names: &HashMap<Vec<u8>, BTreeSet<BString>>,
        name: &BStr,
        exists: impl Fn(&BStr) -> bool,
    ) -> Result<Option<BString>, Error> {
        let mut found = self.others(names, name, exists);
        let first = found.next();
        if let (Some(first), Some(second)) = (first, found.next()) {
            return Err(Error::Unsupported(format!(
                "'{name}' where the index has both '{first}' and '{second}', which the filesystem \
                 takes for the same name"
            )));
        }
        Ok(first.map(ToOwned::to_owned))
    }
}

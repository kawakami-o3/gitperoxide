//! The names of index entries: which are valid, and how `core.ignoreCase` matches them.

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

/// The names of an index by their lowercase form, to find those that differ in case only. Case
/// is that of ASCII, as for git. Names whose entries were removed stay, so what is found has to
/// be looked up in the entries.
#[derive(Default)]
pub(super) struct Folded {
    /// The paths of entries.
    files: HashMap<Vec<u8>, BTreeSet<BString>>,
    /// The directories of entries, and submodules.
    dirs: HashMap<Vec<u8>, BTreeSet<BString>>,
}

impl Folded {
    pub(super) fn new(entries: &Entries) -> Folded {
        let mut out = Folded::default();
        for path in entries.paths() {
            out.insert(path, entries.is_submodule(path));
        }
        out
    }

    pub(super) fn insert(&mut self, path: &BStr, submodule: bool) {
        let add = |names: &mut HashMap<Vec<u8>, BTreeSet<BString>>, name: &BStr| {
            let names = names.entry(name.to_ascii_lowercase()).or_default();
            if !names.contains(name) {
                names.insert(name.to_owned());
            }
        };
        add(&mut self.files, path);
        for dir in parents(path) {
            add(&mut self.dirs, dir);
        }
        if submodule {
            add(&mut self.dirs, path);
        }
    }

    /// The name under which git stores the file `path` with `core.ignoreCase`: directories, then
    /// the whole path, take the case that the index has them in.
    ///
    /// Refused are names that the index has in several other cases, where git's choice depends on
    /// the order of a hash table, and a file and a directory whose names differ in case only,
    /// which git puts into the index together though such a filesystem cannot hold both.
    pub(super) fn find(&self, path: &BStr, entries: &Entries) -> Result<BString, Error> {
        let is_dir = |name: &BStr| entries.has_below(name) || entries.is_submodule(name);
        let is_file = |name: &BStr| entries.contains(name) && !entries.is_submodule(name);
        let clash = |name: &BStr, other: &BStr| {
            Error::Unsupported(format!(
                "'{name}' where the index has '{other}', one a file and the other a directory, \
                 with core.ignoreCase"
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
            match only(&self.dirs, out.as_bstr(), is_dir)? {
                Some(name) => out = name,
                None => {
                    if let Some(file) = others(&self.files, out.as_bstr(), is_file).next() {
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
        if entries.contains(out.as_bstr()) {
            return Ok(out);
        }
        if let Some(name) = only(&self.files, out.as_bstr(), |name| entries.contains(name))? {
            return Ok(name);
        }
        if let Some(dir) = others(&self.dirs, out.as_bstr(), is_dir).next() {
            return Err(clash(path, dir));
        }
        Ok(out)
    }
}

/// The names that differ from `name` in case only and for which `exists` holds.
fn others<'a>(
    names: &'a HashMap<Vec<u8>, BTreeSet<BString>>,
    name: &'a BStr,
    exists: impl Fn(&BStr) -> bool + 'a,
) -> impl Iterator<Item = &'a BStr> {
    names
        .get(&name.to_ascii_lowercase())
        .into_iter()
        .flatten()
        .map(|other| other.as_bstr())
        .filter(move |other| *other != name && exists(other))
}

/// The only one of [`others`], if there is one.
fn only(
    names: &HashMap<Vec<u8>, BTreeSet<BString>>,
    name: &BStr,
    exists: impl Fn(&BStr) -> bool,
) -> Result<Option<BString>, Error> {
    let mut found = others(names, name, exists);
    let first = found.next();
    if let (Some(first), Some(second)) = (first, found.next()) {
        return Err(Error::Unsupported(format!(
            "'{name}' where the index has both '{first}' and '{second}', with core.ignoreCase"
        )));
    }
    Ok(first.map(ToOwned::to_owned))
}

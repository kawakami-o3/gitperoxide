//! Blobs, trees and commits that git made before in this process, for writing them to other
//! repositories without starting git again.
//!
//! The tests build the same repository many times: for git and for gitperoxide, and for each mode.
//! With the fixed identity and dates of [`crate::git::isolate`], the same arguments always give
//! the same objects, and starting git is what takes most of the time of the tests.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::git::{EntryKind, Format};

/// What objects were made from.
#[derive(PartialEq, Eq, Hash)]
pub(crate) enum Key {
    /// The entries of a tree: kind, path and content.
    Tree(Format, Vec<(EntryKind, String, String)>),
    /// The content of a blob.
    Blob(Format, Vec<u8>),
    /// The arguments of `git commit-tree`, with full ids, whose length tells the format.
    Commit(Vec<String>),
}

impl Key {
    pub(crate) fn tree(format: Format, entries: &[(EntryKind, &str, &str)]) -> Key {
        let owned = |(kind, path, content): &(EntryKind, &str, &str)| {
            (*kind, (*path).to_owned(), (*content).to_owned())
        };
        Key::Tree(format, entries.iter().map(owned).collect())
    }
}

/// Loose objects as git wrote them, and the id that it printed.
pub(crate) struct Made {
    pub(crate) id: String,
    /// The path below the object directory and the content of each object.
    objects: Vec<(PathBuf, Vec<u8>)>,
}

fn all() -> &'static Mutex<HashMap<Key, Arc<Made>>> {
    static MADE: OnceLock<Mutex<HashMap<Key, Arc<Made>>>> = OnceLock::new();
    MADE.get_or_init(Mutex::default)
}

/// What was made from `key` before.
pub(crate) fn find(key: &Key) -> Option<Arc<Made>> {
    all().lock().expect("not poisoned").get(key).cloned()
}

/// Keep `made` for [`find`]. Threads that make the same objects at the same time may both do so.
pub(crate) fn remember(key: Key, made: Made) {
    all()
        .lock()
        .expect("not poisoned")
        .insert(key, Arc::new(made));
}

impl Made {
    /// All objects in the object directory `dir`, which has loose objects only.
    pub(crate) fn read_all(id: String, dir: &Path) -> Made {
        let names = |dir: &Path| -> Vec<_> {
            std::fs::read_dir(dir)
                .expect("readable directory")
                .map(|entry| entry.expect("readable directory entry").file_name())
                .collect()
        };
        let mut objects = Vec::new();
        for prefix in names(dir) {
            for rest in names(&dir.join(&prefix)) {
                let path = Path::new(&prefix).join(rest);
                let content = std::fs::read(dir.join(&path)).expect("readable object");
                objects.push((path, content));
            }
        }
        Made { id, objects }
    }

    /// The object `id` in the object directory `dir`, or `None` if it is not a loose object there,
    /// as git writes none that is in a pack or an alternate.
    pub(crate) fn read_one(id: &str, dir: &Path) -> Option<Made> {
        let path = Path::new(&id[..2]).join(&id[2..]);
        let content = std::fs::read(dir.join(&path)).ok()?;
        Some(Made {
            id: id.to_owned(),
            objects: vec![(path, content)],
        })
    }

    /// Write the objects that are missing in the object directory `dir`, as git creates them:
    /// directories with mode 0777 and read-only files with 0444, each reduced by the umask of the
    /// process at the time.
    pub(crate) fn write(&self, dir: &Path) {
        use std::io::Write;

        for (path, content) in &self.objects {
            let path = dir.join(path);
            if path.exists() {
                continue;
            }
            std::fs::create_dir_all(path.parent().expect("a directory for the prefix"))
                .expect("create the directory of an object");
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o444);
            }
            let mut file = options.open(&path).expect("create an object");
            file.write_all(content).expect("write an object");
            #[cfg(not(unix))]
            {
                let mut permissions = file.metadata().expect("readable metadata").permissions();
                permissions.set_readonly(true);
                file.set_permissions(permissions)
                    .expect("make an object read-only");
            }
        }
    }
}

/// Where a repository keeps its objects.
pub(crate) struct Store {
    pub(crate) dir: PathBuf,
    pub(crate) format: Format,
}

impl Store {
    /// The store of the repository at `repo`, bare or not, or `None` for a linked worktree or a
    /// submodule, whose `.git` is a file that leads elsewhere.
    pub(crate) fn of(repo: &Path) -> Option<Store> {
        let git_dir = [repo.join(".git"), repo.to_owned()]
            .into_iter()
            .find(|dir| dir.join("objects").is_dir() && dir.join("config").is_file())?;
        let config = std::fs::read_to_string(git_dir.join("config")).ok()?;
        let format = if config
            .to_ascii_lowercase()
            .contains("objectformat = sha256")
        {
            Format::Sha256
        } else {
            Format::Sha1
        };
        Some(Store {
            dir: git_dir.join("objects"),
            format,
        })
    }
}

//! What is in the worktree, as adding files looks at it.

use std::path::{Path, PathBuf};

use gix::bstr::{BStr, BString};
use gix::index::entry::Stat;

use super::Error;
use super::names::composed;
use crate::checkout::engine::{index_size, is_absent, is_reparse_point, worktree_path};

/// What `lstat` found at a path.
pub(super) struct Found {
    pub(super) file: PathBuf,
    pub(super) kind: Kind,
    pub(super) executable: bool,
    pub(super) stat: Stat,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    File,
    /// On Windows, this may be a junction, which the standard library does not tell apart.
    Symlink,
    Directory,
    Other,
}

#[derive(Clone, Copy)]
pub(super) struct Worktree<'a> {
    repo: &'a gix::Repository,
    root: &'a Path,
    /// `core.precomposeUnicode`
    precompose: bool,
}

impl<'a> Worktree<'a> {
    pub(super) fn new(repo: &'a gix::Repository, root: &'a Path, precompose: bool) -> Self {
        Worktree {
            repo,
            root,
            precompose,
        }
    }

    pub(super) fn precompose(&self) -> bool {
        self.precompose
    }

    /// Fail unless the root is a directory. If it is gone, so is everything in it, which does not
    /// mean that it was deleted.
    pub(super) fn check_root(&self) -> Result<(), Error> {
        let failed = |source| Error::Worktree { path: None, source };
        if std::fs::metadata(self.root).map_err(failed)?.is_dir() {
            return Ok(());
        }
        Err(failed(std::io::ErrorKind::NotADirectory.into()))
    }

    /// `path` with composed characters where git composes those of its arguments and of the names
    /// it reads.
    pub(super) fn composed(&self, path: &BStr) -> BString {
        composed(path, self.precompose).into_owned()
    }

    pub(super) fn path(&self, path: &BStr) -> Result<PathBuf, Error> {
        Ok(worktree_path(self.root, path)?)
    }

    pub(super) fn lstat(&self, path: &BStr) -> Result<Option<Found>, Error> {
        let file = self.path(path)?;
        let metadata = match gix::index::fs::Metadata::from_path_no_follow(&file) {
            Ok(metadata) => metadata,
            Err(err) if is_absent(&err) => return Ok(None),
            Err(err) => return Err(at(path)(err)),
        };
        let is_reparse_point = cfg!(windows)
            && std::fs::symlink_metadata(&file)
                .map(|metadata| is_reparse_point(&metadata))
                .map_err(at(path))?;
        let kind = if metadata.is_symlink() {
            Kind::Symlink
        } else if is_reparse_point {
            Kind::Other
        } else if metadata.is_dir() {
            Kind::Directory
        } else if metadata.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        let mut stat =
            Stat::from_fs(&metadata).map_err(|err| at(path)(std::io::Error::other(err)))?;
        stat.size = index_size(metadata.len());
        Ok(Some(Found {
            executable: metadata.is_executable(),
            file,
            kind,
            stat,
        }))
    }

    /// Whether `one` and `other`, which the filesystem should take for the same name, are the same
    /// file. `None` if one of them does not exist.
    pub(super) fn is_same_file(&self, one: &BStr, other: &BStr) -> Result<Option<bool>, Error> {
        let metadata = |path: &BStr| match std::fs::symlink_metadata(self.path(path)?) {
            Ok(metadata) => Ok(Some(metadata)),
            Err(err) if is_absent(&err) => Ok(None),
            Err(err) => Err(at(path)(err)),
        };
        let (Some(one), Some(other)) = (metadata(one)?, metadata(other)?) else {
            return Ok(None);
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(Some((one.dev(), one.ino()) == (other.dev(), other.ino())))
        }
        #[cfg(not(unix))]
        {
            let _ = (one, other);
            Ok(Some(true))
        }
    }

    /// Whether the directory `path` is the worktree of another repository. A `.git` file counts
    /// even if it leads nowhere, as it may be that of a submodule in the making.
    pub(super) fn is_repository(&self, path: &BStr) -> Result<bool, Error> {
        let dir = self.path(path)?;
        let git = dir.join(".git");
        let git_dir = match std::fs::metadata(&git) {
            Ok(metadata) if metadata.is_dir() => {
                if gix::discover::is_git(&git).is_ok() {
                    git
                } else {
                    // It may be a repository that cannot be read.
                    return match std::fs::File::open(git.join("HEAD")) {
                        Err(err) if !is_absent(&err) => Err(at(path)(err)),
                        _ => Ok(false),
                    };
                }
            }
            Ok(_) => match crate::submodule::git_dir(&dir) {
                Some(git_dir) => git_dir,
                None => return Ok(true),
            },
            Err(err) if is_absent(&err) => return Ok(false),
            Err(err) => return Err(at(path)(err)),
        };
        // `core.worktree` may have put this repository into its own worktree.
        let real = |path: &Path| gix::path::realpath(path).ok();
        let own = real(self.repo.git_dir());
        Ok(own.is_none() || real(&git_dir) != own)
    }
}

/// The error for a failure to read `path` in the worktree.
pub(super) fn at(path: &BStr) -> impl Fn(std::io::Error) -> Error {
    move |source| Error::Worktree {
        path: Some(path.to_owned()),
        source,
    }
}

//! The directory to clone into, and removing what was made there if the clone fails.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::Error;

/// The directory to clone into, with a `.git` in it that this clone made.
///
/// Dropping it removes that, unless [`Destination::keep()`] was called. Whatever has files in it
/// open must be dropped before, as Windows does not remove them otherwise.
///
/// A clone takes time, and someone may take it for stuck, remove the directory, and make another
/// repository there. [`Destination::mark()`] puts a file into `.git` that tells them apart: what
/// does not have it is neither written to nor removed.
pub(super) struct Destination {
    directory: PathBuf,
    created_directory: bool,
    armed: bool,
    /// The name of the file in `.git`, once it is there.
    mark: Option<String>,
}

impl Destination {
    /// Create `directory` if there is none, and an empty `.git` in it. An existing directory must
    /// be empty.
    pub(super) fn create(directory: &Path) -> Result<Destination, Error> {
        // Another current directory must not change what is removed later.
        let directory = std::path::absolute(directory).map_err(Error::Destination)?;
        let created_directory = create_directory(&directory)?;
        // Only what this call created is removed later: another program may be quicker.
        let destination = match std::fs::create_dir(directory.join(".git")) {
            Ok(()) => Destination {
                directory,
                created_directory,
                armed: true,
                mark: None,
            },
            Err(err) => {
                if created_directory {
                    let _ = std::fs::remove_dir(&directory);
                }
                return Err(match err.kind() {
                    ErrorKind::AlreadyExists => Error::DestinationNotEmpty,
                    _ => Error::Destination(err),
                });
            }
        };
        Ok(destination)
    }

    pub(super) fn directory(&self) -> &Path {
        &self.directory
    }

    pub(super) fn git_dir(&self) -> PathBuf {
        self.directory.join(".git")
    }

    /// Put the file into `.git` that tells it from others.
    pub(super) fn mark(&mut self) -> std::io::Result<()> {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let name = format!(
            "gitperoxide-clone-{}-{}-{}",
            std::process::id(),
            now.unwrap_or_default().as_nanos(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.git_dir().join(&name))?;
        self.mark = Some(name);
        Ok(())
    }

    fn is_ours(&self) -> bool {
        // Before there is a mark, gix is filling the directory that was created just now.
        let Some(mark) = &self.mark else {
            return true;
        };
        std::fs::symlink_metadata(self.git_dir().join(mark)).is_ok()
    }

    /// Fail if another repository, or nothing, is where the clone was being made.
    pub(super) fn check(&self) -> Result<(), Error> {
        if self.is_ours() {
            return Ok(());
        }
        Err(Error::Destination(std::io::Error::other(
            "the directory was removed or replaced while the clone was going on",
        )))
    }

    /// Leave everything where it is.
    pub(super) fn keep(mut self) {
        self.armed = false;
        if let Some(mark) = &self.mark {
            let _ = std::fs::remove_file(self.git_dir().join(mark));
        }
    }
}

/// Returns whether the directory was created, rather than there and empty.
fn create_directory(directory: &Path) -> Result<bool, Error> {
    let is_empty =
        || -> std::io::Result<bool> {
            Ok(std::fs::metadata(directory)?.is_dir()
                && std::fs::read_dir(directory)?.next().is_none())
        };
    match is_empty() {
        Ok(true) => return Ok(false),
        Ok(false) => return Err(Error::DestinationNotEmpty),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(Error::Destination(err)),
    }
    // Like git, leave these if the clone fails.
    if let Some(parent) = directory.parent() {
        std::fs::create_dir_all(parent).map_err(Error::Destination)?;
    }
    match std::fs::create_dir(directory) {
        Ok(()) => Ok(true),
        // It was created meanwhile, or is a symbolic link that leads nowhere.
        Err(err) if err.kind() == ErrorKind::AlreadyExists => match is_empty() {
            Ok(true) => Ok(false),
            _ => Err(Error::DestinationNotEmpty),
        },
        Err(err) => Err(Error::Destination(err)),
    }
}

impl Drop for Destination {
    fn drop(&mut self) {
        if !self.armed || !self.is_ours() {
            return;
        }
        let _ = std::fs::remove_dir_all(self.git_dir());
        if self.created_directory {
            // This fails if another program put something there.
            let _ = std::fs::remove_dir(&self.directory);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of its own for a test, which is removed with it.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let unique = format!("gitperoxide-clone-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(unique);
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir(&path).expect("create a directory");
            Scratch(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn only_what_was_created_is_removed() {
        let scratch = Scratch::new("removed");
        let new = scratch.0.join("above/new");
        drop(Destination::create(&new).expect("created"));
        assert!(!new.exists() && scratch.0.join("above").exists());

        let empty = scratch.0.join("empty");
        std::fs::create_dir(&empty).expect("create a directory");
        drop(Destination::create(&empty).expect("created"));
        assert!(empty.exists() && !empty.join(".git").exists());

        let destination = Destination::create(&new).expect("created");
        std::fs::write(new.join("other"), "x").expect("write a file");
        drop(destination);
        assert!(new.join("other").exists() && !new.join(".git").exists());
    }

    #[test]
    fn another_repository_is_not_removed() {
        let scratch = Scratch::new("another");
        let dir = scratch.0.join("new");
        let mut first = Destination::create(&dir).expect("created");
        first.mark().expect("marked");
        assert!(first.check().is_ok());
        std::fs::remove_dir_all(&dir).expect("remove it");
        assert!(first.check().is_err());
        let mut second = Destination::create(&dir).expect("created");
        second.mark().expect("marked");
        assert!(matches!(first.check(), Err(Error::Destination(_))));
        drop(first);
        assert!(second.check().is_ok());
        let git_dir = second.git_dir();
        second.keep();
        let left = std::fs::read_dir(git_dir).expect("it is there").count();
        assert_eq!(left, 0, "the mark is removed");
    }

    #[test]
    fn a_directory_in_use_is_left_alone() {
        let scratch = Scratch::new("in-use");
        let dir = scratch.0.join("new");
        let first = Destination::create(&dir).expect("created");
        assert!(matches!(
            Destination::create(&dir),
            Err(Error::DestinationNotEmpty)
        ));
        assert!(first.git_dir().exists());
        first.keep();
        assert!(dir.join(".git").exists());
    }
}

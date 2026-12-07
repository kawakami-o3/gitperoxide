//! Checkout scenarios.
//!
//! Scenarios that succeed run with the git CLI and with gitperoxide from the same initial state,
//! and the resulting index, worktree, refs and status are compared. Scenarios that gitperoxide
//! refuses check that it changed nothing; git is not asked, since it handles many of them.

use std::path::{Path, PathBuf};

use gitperoxide::checkout;
use gitperoxide_testsuite::driver::{
    CheckoutResult, Driver, GitCli, Gitperoxide, Mode, checkout_with_gitperoxide,
};
use gitperoxide_testsuite::git::{self, EntryKind, Format};
use gitperoxide_testsuite::snapshot::{self, Snapshot};

use EntryKind::{Executable, File, Submodule, Symlink};

type Entry<'a> = (EntryKind, &'a str, &'a str);

/// A repository whose `HEAD` is at a commit of the `head` entries, checked out, and which has the
/// commit `target` of the `target` entries on the branch `target`.
struct Repo {
    _dir: tempfile::TempDir,
    path: PathBuf,
    head: Vec<(EntryKind, String, String)>,
    target: Vec<(EntryKind, String, String)>,
    /// The commit of the target entries.
    target_commit: String,
    /// The tree of the target entries.
    target_tree: String,
}

impl Repo {
    /// With no `head` entries, `HEAD` is unborn.
    fn new(format: Format, head: &[Entry<'_>], target: &[Entry<'_>]) -> Repo {
        Repo::configured(format, &[], head, target)
    }

    /// Like [`Repo::new`], with `config` (key and value pairs) set before anything is checked
    /// out.
    fn configured(
        format: Format,
        config: &[(&str, &str)],
        head: &[Entry<'_>],
        target: &[Entry<'_>],
    ) -> Repo {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let path = dir.path().join("repo");
        git::init(&path, format, false);
        for (key, value) in config {
            git::run(&path, &["config", key, value]);
        }
        let mut parents = Vec::new();
        if !head.is_empty() {
            let tree = git::tree(&path, head);
            let commit = git::commit_tree(&path, &tree, &[], "head");
            git::run(&path, &["reset", "--quiet", "--hard", &commit]);
            parents.push(commit);
        }
        let target_tree = git::tree(&path, target);
        let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
        let target_commit = git::commit_tree(&path, &target_tree, &parents, "target");
        git::run(&path, &["update-ref", "refs/heads/target", &target_commit]);
        let owned = |entries: &[Entry<'_>]| {
            entries
                .iter()
                .map(|(kind, path, content)| (*kind, (*path).to_owned(), (*content).to_owned()))
                .collect()
        };
        Repo {
            _dir: dir,
            path,
            head: owned(head),
            target: owned(target),
            target_commit,
            target_tree,
        }
    }

    /// Write `content` to `path` in the worktree, creating parent directories.
    fn write(&self, path: &str, content: &str) {
        let file = self.path.join(path);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("create directories");
        std::fs::write(file, content).expect("write file");
    }

    fn git(&self, args: &[&str]) -> String {
        git::run(&self.path, args)
    }

    /// The paths whose entry is the same in both trees.
    fn unchanged_paths(&self) -> Vec<&str> {
        self.target
            .iter()
            .filter(|entry| self.head.contains(entry))
            .map(|(_, path, _)| path.as_str())
            .collect()
    }

    fn index_path(&self) -> PathBuf {
        self.path
            .join(self.git(&["rev-parse", "--git-path", "index"]))
    }
}

/// Run a checkout of `target(repo)` in `mode` with both drivers, each in a repository made by
/// `setup`, and check that both agree. Return the result.
///
/// Besides the comparison, this checks for each driver that files whose entry does not change
/// keep their inode and modification time and, if the checkout succeeded, that `git write-tree`
/// gives the target tree. For gitperoxide, it checks that every index entry records the
/// metadata the file has.
fn compare(
    format: Format,
    mode: Mode,
    setup: impl Fn(Format) -> Repo,
    target: impl Fn(&Repo) -> String,
) -> CheckoutResult {
    let drivers: [&dyn Driver; 2] = [&GitCli, &Gitperoxide];
    let runs = drivers.map(|driver| {
        let repo = setup(format);
        let before = snapshot::file_identities(&repo.path);
        let result = driver.checkout_tree(&repo.path, &target(&repo), mode);
        let context = format!("{format:?} {mode:?} {}", driver.name());
        if driver.name() == "gitperoxide" && matches!(result, CheckoutResult::Ok { .. }) {
            assert_eq!(
                snapshot::stat_mismatches(&repo.path),
                Vec::<String>::new(),
                "{context}: index entries and files disagree"
            );
        }
        let state = Snapshot::take(&repo.path);
        let after = snapshot::file_identities(&repo.path);
        for path in repo.unchanged_paths() {
            assert_eq!(
                before.get(path),
                after.get(path),
                "{context}: the unchanged file '{path}' was touched"
            );
        }
        if matches!(result, CheckoutResult::Ok { .. }) {
            assert_eq!(
                repo.git(&["write-tree"]),
                repo.target_tree,
                "{context}: the index is not the target tree"
            );
        }
        make_writable(&repo.path);
        (result, state)
    });
    let comparable = |(result, state): &(CheckoutResult, Snapshot)| {
        let result = match result {
            CheckoutResult::Error(_) => CheckoutResult::Error(String::new()),
            other => other.clone(),
        };
        (result, state.clone())
    };
    assert_eq!(
        comparable(&runs[0]),
        comparable(&runs[1]),
        "{format:?} {mode:?}: git and gitperoxide disagree"
    );
    let [(result, _), _] = runs;
    result
}

/// Like [`compare`], checking out the target commit, in both formats and modes, and expecting
/// success without files that could not be removed.
fn compare_success(setup: impl Fn(Format) -> Repo) {
    for format in Format::ALL {
        for mode in Mode::ALL {
            let result = compare(format, mode, &setup, |repo| repo.target_commit.clone());
            assert_eq!(
                result,
                CheckoutResult::Ok {
                    not_removed: Vec::new()
                },
                "{format:?} {mode:?}"
            );
        }
    }
}

/// Check out `target` in `repo` with gitperoxide, expect an error that `expected` accepts, and
/// check that the index file, the worktree, `HEAD` and the refs did not change.
fn refused(
    repo: &Repo,
    target: &str,
    mode: Mode,
    interrupted: bool,
    expected: impl Fn(&checkout::Error) -> bool,
) {
    let index_path = repo.index_path();
    let mut lock_path = index_path.clone().into_os_string();
    lock_path.push(".lock");
    let lock_existed = Path::new(&lock_path).exists();
    let index_before = std::fs::read(&index_path).ok();
    let before = Snapshot::take(&repo.path);

    let result = checkout_with_gitperoxide(&repo.path, target, mode, interrupted);
    assert!(
        matches!(&result, Err(err) if expected(err)),
        "{mode:?}: unexpected result {result:?}"
    );

    assert_eq!(
        std::fs::read(&index_path).ok(),
        index_before,
        "{mode:?}: the index changed"
    );
    assert_eq!(
        Path::new(&lock_path).exists(),
        lock_existed,
        "{mode:?}: the index lock was left behind or removed"
    );
    assert_eq!(
        Snapshot::take(&repo.path),
        before,
        "{mode:?}: the repository changed"
    );
}

/// Run `setup` in both formats and modes, check out the target commit with gitperoxide, and
/// expect [`checkout::Error::Unsupported`] with a message containing `reason`, without any change.
fn unsupported(reason: &str, setup: impl Fn(Format) -> Repo) {
    for format in Format::ALL {
        for mode in Mode::ALL {
            let repo = setup(format);
            refused(
                &repo,
                &repo.target_commit,
                mode,
                false,
                |err| matches!(err, checkout::Error::Unsupported(message) if message.contains(reason)),
            );
        }
    }
}

/// Make every directory below `root` writable again, so that the temporary directory can be
/// removed after scenarios that made some read-only.
fn make_writable(root: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for item in snapshot::worktree(root) {
            if item.kind == snapshot::ItemKind::Directory {
                std::fs::set_permissions(
                    root.join(&item.path),
                    std::fs::Permissions::from_mode(0o755),
                )
                .expect("make the directory writable");
            }
        }
    }
    #[cfg(not(unix))]
    let _ = root;
}

/// Whether the filesystem of the temporary directory ignores case.
fn filesystem_ignores_case() -> bool {
    let dir = tempfile::tempdir().expect("create temporary directory");
    std::fs::write(dir.path().join("probe"), "").expect("write probe");
    dir.path().join("PROBE").exists()
}

const BASE: &[Entry<'static>] = &[
    (File, "a", "a\n"),
    (File, "dir/b", "b\n"),
    (File, "dir/sub/c", "c\n"),
];

// Scenarios that succeed.

#[test]
fn files_are_added_modified_and_removed() {
    compare_success(|format| {
        let repo = Repo::new(
            format,
            &[
                (File, "a", "a\n"),
                (File, "same", "same\n"),
                (File, "keep/same", "same\n"),
                (File, "gone/deep/x", "x\n"),
                (File, "gone/y", "y\n"),
                (File, "kept/z", "z\n"),
                (File, "nested/old", "old\n"),
            ],
            &[
                (File, "a", "a changed\n"),
                (File, "same", "same\n"),
                (File, "keep/same", "same\n"),
                (File, "added", "added\n"),
                (File, "new/deeper/file", "new\n"),
                (File, "nested/new", "new\n"),
            ],
        );
        // `kept` keeps an untracked file, so it is not removed when `kept/z` is.
        repo.write("kept/untracked", "untracked\n");
        repo
    });
}

#[test]
fn checking_out_the_current_tree_writes_nothing() {
    compare_success(|format| Repo::new(format, BASE, BASE));
}

/// The index is written without a checksum, as git writes it with these settings.
#[test]
fn index_without_checksum() {
    for config in [("index.skipHash", "true"), ("feature.manyFiles", "true")] {
        compare_success(|format| {
            Repo::configured(format, &[config], BASE, &[(File, "a", "changed\n")])
        });
        for format in Format::ALL {
            let repo = Repo::configured(format, &[config], BASE, &[(File, "a", "changed\n")]);
            let result =
                checkout_with_gitperoxide(&repo.path, &repo.target_commit, Mode::Safe, false);
            assert!(result.is_ok(), "{config:?} {format:?}: {result:?}");
            let index = std::fs::read(repo.index_path()).expect("read index");
            let hash_len = match format {
                Format::Sha1 => 20,
                Format::Sha256 => 32,
            };
            let checksum = &index[index.len() - hash_len..];
            assert!(
                checksum.iter().all(|byte| *byte == 0),
                "{config:?} {format:?}"
            );
            repo.git(&["status"]);
        }
    }
}

#[test]
fn checkout_with_an_unborn_head() {
    compare_success(|format| Repo::new(format, &[], BASE));
}

#[test]
fn trees_commits_and_tags_are_accepted() {
    let setup = |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        repo.git(&["tag", "-a", "-m", "tag", "tag", "target"]);
        repo.git(&["tag", "-a", "-m", "tag of a tag", "tag-of-tag", "tag"]);
        repo
    };
    let targets: [fn(&Repo) -> String; 4] = [
        |repo| repo.target_tree.clone(),
        |repo| repo.target_commit.clone(),
        |repo| repo.git(&["rev-parse", "tag"]),
        |repo| repo.git(&["rev-parse", "tag-of-tag"]),
    ];
    for format in Format::ALL {
        for mode in Mode::ALL {
            for target in targets {
                let result = compare(format, mode, setup, target);
                assert_eq!(
                    result,
                    CheckoutResult::Ok {
                        not_removed: Vec::new()
                    }
                );
            }
        }
    }
}

#[test]
fn renaming_a_file_to_another_case() {
    if !filesystem_ignores_case() {
        eprintln!("skipped: the filesystem of the temporary directory distinguishes case");
        return;
    }
    compare_success(|format| {
        Repo::new(
            format,
            &[(File, "file", "content\n"), (File, "dir/name", "name\n")],
            &[(File, "FILE", "content\n"), (File, "dir/Name", "other\n")],
        )
    });
}

/// git refuses this in its safe mode when an untracked file keeps the directory from being
/// removed, and writes into the directory of the old name otherwise; gitperoxide refuses both.
#[test]
fn renaming_a_directory_to_another_case_is_not_supported() {
    if !filesystem_ignores_case() {
        eprintln!("skipped: the filesystem of the temporary directory distinguishes case");
        return;
    }
    for untracked in [false, true] {
        unsupported(
            "the directory 'SUB' of 'SUB/x' exists in the worktree in another case",
            |format| {
                let repo = Repo::new(
                    format,
                    &[(File, "a", "a\n"), (File, "sub/x", "x\n")],
                    &[(File, "a", "a\n"), (File, "SUB/x", "x\n")],
                );
                if untracked {
                    repo.write("sub/untracked", "untracked\n");
                }
                repo
            },
        );
    }
}

/// git and gitperoxide carry out the other changes, do not write the index, and fail. Afterwards
/// `git read-tree --reset -u` completes the checkout.
#[cfg(unix)]
#[test]
fn files_that_cannot_be_written() {
    use std::os::unix::fs::PermissionsExt;

    let setup = |format| {
        let repo = Repo::new(
            format,
            &[
                (File, "a", "a\n"),
                (File, "locked/changed", "old\n"),
                (File, "gone", "gone\n"),
            ],
            &[
                (File, "a", "a changed\n"),
                (File, "locked/changed", "new\n"),
                (File, "locked/added", "added\n"),
                (File, "added", "added\n"),
            ],
        );
        let locked = repo.path.join("locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555))
            .expect("make the directory read-only");
        repo
    };
    for format in Format::ALL {
        for mode in Mode::ALL {
            let result = compare(format, mode, setup, |repo| repo.target_commit.clone());
            assert_eq!(
                result,
                CheckoutResult::WriteFailed {
                    failed: vec!["locked/added".into(), "locked/changed".into()],
                    not_removed: Vec::new(),
                },
                "{format:?} {mode:?}"
            );

            let repo = setup(format);
            let result = Gitperoxide.checkout_tree(&repo.path, &repo.target_commit, mode);
            assert!(matches!(result, CheckoutResult::WriteFailed { .. }));
            std::fs::set_permissions(
                repo.path.join("locked"),
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("make the directory writable");
            repo.git(&["read-tree", "--reset", "-u", &repo.target_commit]);
            assert_eq!(repo.git(&["write-tree"]), repo.target_tree);
            git::run(&repo.path, &["diff", "--quiet"]);
        }
    }
}

/// As with git, a file that cannot be removed is left untracked and the checkout succeeds.
#[cfg(unix)]
#[test]
fn files_that_cannot_be_removed() {
    use std::os::unix::fs::PermissionsExt;

    let setup = |format| {
        let repo = Repo::new(
            format,
            &[(File, "a", "a\n"), (File, "locked/gone", "gone\n")],
            &[(File, "a", "a changed\n")],
        );
        std::fs::set_permissions(
            repo.path.join("locked"),
            std::fs::Permissions::from_mode(0o555),
        )
        .expect("make the directory read-only");
        repo
    };
    for format in Format::ALL {
        for mode in Mode::ALL {
            let result = compare(format, mode, setup, |repo| repo.target_commit.clone());
            assert_eq!(
                result,
                CheckoutResult::Ok {
                    not_removed: vec!["locked/gone".into()]
                },
                "{format:?} {mode:?}"
            );
        }
    }
}

// Scenarios that gitperoxide refuses with `Error::Unsupported`.

#[test]
fn staged_changes_are_not_supported() {
    unsupported("'dir/b' has local changes", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        repo.write("dir/b", "staged\n");
        repo.git(&["add", "dir/b"]);
        repo
    });
    unsupported("'staged' has local changes", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        repo.write("staged", "staged\n");
        repo.git(&["add", "staged"]);
        repo
    });
}

#[test]
fn intent_to_add_entries_are_not_supported() {
    unsupported("intent-to-add", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        repo.write("new", "new\n");
        repo.git(&["add", "--intent-to-add", "new"]);
        repo
    });
}

#[test]
fn modified_files_are_not_supported() {
    unsupported("'dir/b' was changed in the worktree", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        repo.write("dir/b", "modified\n");
        repo
    });
}

#[test]
fn removed_files_are_not_supported() {
    unsupported("'dir/b' was changed in the worktree", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        std::fs::remove_file(repo.path.join("dir/b")).expect("remove file");
        repo
    });
}

/// A modification that keeps the size, inode and modification time of the file, made after the
/// index was written: only the content shows it.
#[test]
fn racily_clean_modifications_are_not_supported() {
    unsupported("'dir/b' was changed in the worktree", |format| {
        let repo = Repo::configured(
            format,
            &[("core.trustCTime", "false")],
            BASE,
            &[(File, "a", "changed\n")],
        );
        let file = repo.path.join("dir/b");
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let set_mtime = || {
            std::fs::File::options()
                .write(true)
                .open(&file)
                .and_then(|file| file.set_modified(future))
                .expect("set the modification time");
        };
        set_mtime();
        repo.git(&["update-index", "--refresh"]);
        std::fs::write(&file, "B\n").expect("write in place, keeping the size");
        set_mtime();
        repo
    });
}

/// gix-status skips assume-unchanged entries, so their files cannot be examined.
#[test]
fn assume_unchanged_entries_are_not_supported() {
    unsupported("assume-unchanged", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        repo.git(&["update-index", "--assume-unchanged", "dir/b"]);
        repo
    });
}

#[test]
fn untracked_and_ignored_files_at_new_paths_are_not_supported() {
    let target: &[Entry<'_>] = &[(File, "a", "a\n"), (File, "new", "new\n")];
    unsupported(
        "'new' exists in the worktree but is not tracked",
        |format| {
            let repo = Repo::new(format, BASE, target);
            repo.write("new", "untracked\n");
            repo
        },
    );
    unsupported(
        "'new' exists in the worktree but is not tracked",
        |format| {
            let repo = Repo::new(format, BASE, target);
            repo.write(".git/info/exclude", "new\n");
            repo.write("new", "ignored\n");
            repo
        },
    );
    unsupported(
        "'new' exists in the worktree but is not tracked",
        |format| {
            let repo = Repo::new(format, BASE, target);
            repo.write("new/inside", "untracked\n");
            repo
        },
    );
}

#[test]
fn non_directories_at_parents_of_new_paths_are_not_supported() {
    let target: &[Entry<'_>] = &[(File, "a", "a\n"), (File, "new/deeper/file", "new\n")];
    unsupported(
        "'new/deeper' in the worktree is not a directory",
        |format| {
            let repo = Repo::new(format, BASE, target);
            repo.write("new/deeper", "untracked\n");
            repo
        },
    );
    #[cfg(unix)]
    unsupported("'new' in the worktree is not a directory", |format| {
        let repo = Repo::new(format, BASE, target);
        std::os::unix::fs::symlink("dir", repo.path.join("new")).expect("create symlink");
        repo
    });
}

/// git checks this out, but gitperoxide only accepts files renamed to another case.
#[test]
fn a_directory_replaced_by_a_file_of_another_case_is_not_supported() {
    unsupported("'FOO' changes between a file and a directory", |format| {
        Repo::configured(
            format,
            &[("core.ignoreCase", "true")],
            &[(File, "a", "a\n"), (File, "foo/bar", "bar\n")],
            &[(File, "a", "a\n"), (File, "FOO", "foo\n")],
        )
    });
}

/// git checks these out, but in the worktree one path overwrites the other.
#[test]
fn paths_of_the_target_that_the_filesystem_treats_as_one_are_not_supported() {
    unsupported("both 'Foo' and 'foo'", |format| {
        Repo::configured(
            format,
            &[("core.ignoreCase", "true")],
            BASE,
            &[(File, "Foo", "file\n"), (File, "foo/bar", "bar\n")],
        )
    });
    unsupported("both 'DIR' and 'dir'", |format| {
        Repo::configured(
            format,
            &[("core.ignoreCase", "true")],
            BASE,
            &[(File, "dir/b", "b\n"), (File, "DIR/c", "c\n")],
        )
    });
    unsupported("which are the same path in this worktree", |format| {
        Repo::configured(
            format,
            &[("core.precomposeUnicode", "true")],
            BASE,
            &[
                (File, "caf\u{e9}", "composed\n"),
                (File, "cafe\u{301}", "decomposed\n"),
            ],
        )
    });
}

#[test]
fn modes_other_than_regular_files_are_not_supported() {
    let submodule = |format| match format {
        Format::Sha1 => "1".repeat(40),
        Format::Sha256 => "1".repeat(64),
    };
    for kind in [Executable, Symlink, Submodule] {
        unsupported("has mode", |format| {
            let content = match kind {
                Submodule => submodule(format),
                _ => "a\n".to_owned(),
            };
            Repo::new(
                format,
                BASE,
                &[(File, "a", "a\n"), (kind, "other", &content)],
            )
        });
        unsupported("has mode", |format| {
            let content = match kind {
                Submodule => submodule(format),
                _ => "a\n".to_owned(),
            };
            Repo::new(
                format,
                &[(File, "a", "a\n"), (kind, "other", &content)],
                BASE,
            )
        });
    }
}

#[test]
fn changes_between_files_and_directories_are_not_supported() {
    unsupported("'a' changes between a file and a directory", |format| {
        Repo::new(format, BASE, &[(File, "a/inside", "a\n")])
    });
    unsupported("'dir' changes between a file and a directory", |format| {
        Repo::new(format, BASE, &[(File, "a", "a\n"), (File, "dir", "d\n")])
    });
}

#[test]
fn unmerged_entries_are_not_supported() {
    unsupported("the unmerged path 'dir/b'", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        let id = repo.git(&["rev-parse", "HEAD:dir/b"]);
        repo.git(&["update-index", "--force-remove", "dir/b"]);
        let stages = format!("100644 {id} 1\tdir/b\n100644 {id} 2\tdir/b\n100644 {id} 3\tdir/b\n");
        git::run_with(
            &repo.path,
            &["update-index", "--index-info"],
            stages.as_bytes(),
            &[],
        );
        repo
    });
}

#[test]
fn sparse_checkouts_are_not_supported() {
    unsupported("core.sparseCheckout", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        repo.git(&["config", "core.sparseCheckout", "true"]);
        repo
    });
    unsupported("'dir/b' is marked skip-worktree", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        repo.git(&["update-index", "--skip-worktree", "dir/b"]);
        repo
    });
    // A sparse index records directories outside the sparse-checkout cone as single entries.
    // Sparse checkout itself is turned off again, so that the index is what gets refused.
    unsupported("a sparse index", |format| {
        let repo = Repo::new(
            format,
            &[
                (File, "a", "a\n"),
                (File, "dir/b", "b\n"),
                (File, "other/c", "c\n"),
            ],
            &[
                (File, "a", "changed\n"),
                (File, "dir/b", "b\n"),
                (File, "other/c", "c\n"),
            ],
        );
        repo.git(&["sparse-checkout", "set", "--cone", "--sparse-index", "dir"]);
        // `git sparse-checkout` sets it in the worktree's configuration.
        repo.git(&["config", "--worktree", "core.sparseCheckout", "false"]);
        assert!(repo.git(&["ls-files", "--sparse"]).contains("other/"));
        repo
    });
}

/// git 2.54 as built for macOS refuses to work in such a repository ("compatibility hash
/// algorithm support requires Rust"), so the state is compared without it.
#[test]
fn compat_object_formats_are_not_supported() {
    for format in Format::ALL {
        for mode in Mode::ALL {
            let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
            let other = match format {
                Format::Sha1 => "sha256",
                Format::Sha256 => "sha1",
            };
            repo.git(&["config", "core.repositoryFormatVersion", "1"]);
            repo.git(&["config", "extensions.compatObjectFormat", other]);
            let git_dir = repo.path.join(".git");
            let read = |name: &str| std::fs::read(git_dir.join(name)).ok();
            let (index, head, worktree) =
                (read("index"), read("HEAD"), snapshot::worktree(&repo.path));

            let result = checkout_with_gitperoxide(&repo.path, &repo.target_commit, mode, false);
            assert!(
                matches!(&result, Err(checkout::Error::Unsupported(message)) if message.contains("compatObjectFormat")),
                "{mode:?}: unexpected result {result:?}"
            );
            assert_eq!(read("index"), index);
            assert_eq!(read("HEAD"), head);
            assert!(!git_dir.join("index.lock").exists());
            assert_eq!(snapshot::worktree(&repo.path), worktree);
        }
    }
}

#[test]
fn conversions_are_not_supported() {
    for (attributes, reason) in [
        ("new text eol=crlf\n", "'new' would be converted"),
        ("new ident\n", "the 'ident' attribute of 'new'"),
        (
            "new working-tree-encoding=UTF-16\n",
            "the 'working-tree-encoding' attribute of 'new'",
        ),
        ("new filter=anything\n", "the 'filter' attribute of 'new'"),
    ] {
        unsupported(reason, |format| {
            Repo::new(
                format,
                BASE,
                &[
                    (File, ".gitattributes", attributes),
                    (File, "a", "a\n"),
                    (File, "new", "new\nlines\n"),
                ],
            )
        });
    }
    unsupported("'a' would be converted", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "a\nchanged\n")]);
        repo.git(&["config", "core.autocrlf", "true"]);
        repo
    });
    // git reads `.gitattributes` files of the worktree that the index does not have.
    for ignored in [false, true] {
        unsupported("'new' would be converted", |format| {
            let repo = Repo::new(format, BASE, &[(File, "a", "a\n"), (File, "new", "new\n")]);
            repo.write(".gitattributes", "* text eol=crlf\n");
            if ignored {
                repo.write(".git/info/exclude", ".gitattributes\n");
            }
            repo
        });
    }
}

/// A filesystem that ignores case reads these as `.gitattributes`.
#[test]
fn gitattributes_in_another_case_are_not_supported() {
    unsupported(
        "'sub/.gitattribute\u{17f}', which a filesystem may store as .gitattributes",
        |format| {
            Repo::new(
                format,
                &[
                    (File, "a", "a\n"),
                    (File, "sub/.gitattribute\u{17f}", "* -text\n"),
                ],
                &[
                    (File, "a", "a\n"),
                    (File, "sub/.gitattribute\u{17f}", "* text\n"),
                    (File, "sub/new", "new\n"),
                ],
            )
        },
    );
    let head: &[Entry<'_>] = &[
        (File, "a", "a\n"),
        (File, "sub/.GITATTRIBUTES", "* -text\n"),
    ];
    unsupported(
        "'sub/.GITATTRIBUTES', which a filesystem may store as .gitattributes",
        |format| Repo::new(format, head, &[(File, "a", "a\nchanged\n")]),
    );
    unsupported(
        "'sub/.GITATTRIBUTES', which a filesystem may store as .gitattributes",
        |format| {
            Repo::new(
                format,
                head,
                &[
                    (File, "a", "a\nchanged\n"),
                    (File, "sub/.GITATTRIBUTES", "* text\n"),
                ],
            )
        },
    );
}

/// A filesystem that ignores case reads `SUB/.gitattributes` for files in `sub`, even when
/// `core.ignoreCase` is false.
#[test]
fn files_in_another_case_of_a_directory_with_gitattributes_are_not_supported() {
    let head: &[Entry<'_>] = &[
        (File, "a", "a\n"),
        (File, "SUB/.gitattributes", "* -text\n"),
    ];
    for target in [
        &[
            (File, "a", "a\n"),
            (File, "SUB/.gitattributes", "* text eol=crlf\n"),
            (File, "sub/new", "new\n"),
        ][..],
        &[
            (File, "a", "a\n"),
            (File, "SUB/.gitattributes", "* -text\n"),
            (File, "sub/new", "new\n"),
        ][..],
    ] {
        unsupported(
            "'sub/new' is in a directory that a filesystem may store as 'SUB'",
            |format| Repo::configured(format, &[("core.ignoreCase", "false")], head, target),
        );
    }
    // Filesystems also fold the case of other letters, and Unicode composition.
    for (attribute_dir, written) in [("\u{c4}", "\u{e4}/new"), ("x/a\u{308}", "x/\u{e4}/new")] {
        let attributes = format!("{attribute_dir}/.gitattributes");
        unsupported(&format!("'{written}' is in a directory that"), |format| {
            Repo::configured(
                format,
                &[
                    ("core.ignoreCase", "false"),
                    ("core.precomposeUnicode", "false"),
                ],
                &[(File, "a", "a\n"), (File, &attributes, "* -text\n")],
                &[
                    (File, "a", "a\n"),
                    (File, &attributes, "* text eol=crlf\n"),
                    (File, written, "new\n"),
                ],
            )
        });
    }
}

/// The worktree still has the file while the checkout is checked, but git writes without it.
#[test]
fn removing_gitattributes_while_writing_is_not_supported() {
    unsupported("removing 'dir/.gitattributes'", |format| {
        Repo::new(
            format,
            &[
                (File, "a", "a\n"),
                (File, "dir/.gitattributes", "* -text\n"),
            ],
            &[(File, "a", "a\nchanged\n")],
        )
    });
}

/// gix gives `info/attributes` lower precedence than `.gitattributes` files, unlike git.
#[test]
fn info_attributes_are_not_supported() {
    unsupported("info/attributes", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        repo.write(".git/info/attributes", "*.txt -text\n");
        repo
    });
}

/// A linked worktree uses the `info/attributes` of the repository it belongs to.
#[test]
fn info_attributes_of_the_main_repository_are_not_supported_in_linked_worktrees() {
    for format in Format::ALL {
        for mode in Mode::ALL {
            let main = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
            main.write(".git/info/attributes", "*.txt -text\n");
            let linked = main.path.with_file_name("linked");
            main.git(&[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                linked.to_str().expect("temporary paths are UTF-8"),
                "HEAD",
            ]);
            assert!(!linked.join(".git").is_dir());
            let repo = Repo {
                _dir: tempfile::tempdir().expect("create temporary directory"),
                path: linked,
                head: main.head.clone(),
                target: main.target.clone(),
                target_commit: main.target_commit.clone(),
                target_tree: main.target_tree.clone(),
            };
            let main_attributes = std::fs::canonicalize(main.path.join(".git/info/attributes"))
                .expect("the file exists");
            let reason = format!("attributes in {}", main_attributes.display());
            refused(
                &repo,
                &repo.target_commit,
                mode,
                false,
                |err| matches!(err, checkout::Error::Unsupported(message) if message.contains(&reason)),
            );
        }
    }
}

#[test]
fn shared_repositories_are_not_supported() {
    unsupported("core.sharedRepository=group", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        repo.git(&["config", "core.sharedRepository", "group"]);
        repo
    });
    unsupported("core.sharedRepository=0600", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        repo.git(&["config", "core.sharedRepository", "0600"]);
        repo
    });
    // git reads the key without a value as `true`.
    unsupported("core.sharedRepository without a value", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        let config = repo.path.join(".git/config");
        let mut text = std::fs::read_to_string(&config).expect("read config");
        text.push_str("[core]\n\tsharedRepository\n");
        std::fs::write(&config, text).expect("write config");
        repo
    });
}

// Other refusals.

#[test]
fn bare_repositories_have_no_worktree() {
    for format in Format::ALL {
        for mode in Mode::ALL {
            let dir = tempfile::tempdir().expect("create temporary directory");
            let path = dir.path().join("bare.git");
            git::init(&path, format, true);
            let tree = git::tree(&path, BASE);
            let result = checkout_with_gitperoxide(&path, &tree, mode, false);
            assert!(
                matches!(result, Err(checkout::Error::NoWorktree)),
                "{result:?}"
            );
            assert!(!path.join("index").exists());
        }
    }
}

#[test]
fn a_locked_index_is_not_changed() {
    for format in Format::ALL {
        for mode in Mode::ALL {
            let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
            repo.write(".git/index.lock", "held by another process\n");
            refused(&repo, &repo.target_commit, mode, false, |err| {
                matches!(err, checkout::Error::Locked)
            });
            assert_eq!(
                std::fs::read_to_string(repo.path.join(".git/index.lock")).expect("lock exists"),
                "held by another process\n"
            );
        }
    }
}

#[test]
fn invalid_paths_are_refused() {
    for format in Format::ALL {
        for mode in Mode::ALL {
            for name in [".git", ".GIT", "..", "git~1"] {
                let repo = Repo::new(format, BASE, BASE);
                let blob =
                    git::run_with(&repo.path, &["hash-object", "-w", "--stdin"], b"x\n", &[]);
                let tree = git::run_with(
                    &repo.path,
                    &["mktree"],
                    format!("100644 blob {blob}\t{name}\n").as_bytes(),
                    &[],
                );
                refused(&repo, &tree, mode, false, |err| {
                    matches!(err, checkout::Error::InvalidPath(_))
                });
            }
        }
    }
}

#[test]
fn objects_that_do_not_lead_to_a_tree_are_refused() {
    for format in Format::ALL {
        for mode in Mode::ALL {
            let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
            let blob = repo.git(&["rev-parse", "HEAD:a"]);
            refused(&repo, &blob, mode, false, |err| {
                matches!(err, checkout::Error::NotATree(_))
            });
            let missing = blob.replace(|c: char| c != '0', "0").replacen('0', "1", 1);
            refused(&repo, &missing, mode, false, |err| {
                matches!(err, checkout::Error::NotATree(_))
            });
        }
    }
}

#[test]
fn an_interrupted_checkout_changes_nothing() {
    for format in Format::ALL {
        for mode in Mode::ALL {
            let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
            refused(&repo, &repo.target_commit, mode, true, |err| {
                matches!(err, checkout::Error::Interrupted)
            });
        }
    }
}

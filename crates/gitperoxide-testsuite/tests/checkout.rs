//! Checkout scenarios.
//!
//! Scenarios that succeed run with the git CLI and with gitperoxide from the same initial state,
//! and the resulting index, worktree, refs and status are compared. Scenarios that gitperoxide
//! refuses as unsupported check that it changed nothing; git is not asked, since it handles many
//! of them.
//!
//! Scenarios with local changes (`local_changes`) always run with both, and compare the outcome:
//! the state left behind if both succeed, and the first refused path if both refuse. Where
//! gitperoxide deliberately differs from git, the scenario states both outcomes.

use std::path::{Path, PathBuf};

use gitperoxide::checkout;
use gitperoxide_testsuite::driver::{
    CheckoutResult, Driver, GitCli, Gitperoxide, Mode, Refusal, checkout_with_gitperoxide, open,
};
use gitperoxide_testsuite::git::{self, EntryKind, Format};
use gitperoxide_testsuite::local_changes;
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

    fn head_commit(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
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
        if let Some(dir) = git::own_git_dir(&self.path) {
            return dir.join("index");
        }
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

/// A path longer than the 260 characters Windows allows without the long path prefix, which
/// Git for Windows refuses to write unless `core.longPaths` is set.
#[test]
fn paths_longer_than_windows_allows() {
    let long = [
        "d".repeat(60),
        "e".repeat(60),
        "f".repeat(60),
        "g".repeat(60),
        "h".repeat(60),
    ]
    .join("/")
        + "/file";
    let target: &[Entry<'_>] = &[(File, &long, "long\n")];
    if cfg!(windows) {
        // git fails to write the file; gitperoxide refuses before changing anything.
        unsupported("too long for Windows without core.longPaths", |format| {
            Repo::new(format, BASE, target)
        });
        compare_success(|format| {
            Repo::configured(format, &[("core.longPaths", "true")], BASE, target)
        });
    } else {
        compare_success(|format| Repo::new(format, BASE, target));
    }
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

/// A file replaced by a directory whose name differs in case, or the other way round. git's
/// result depends on `core.ignoreCase`; gitperoxide refuses both directions with either
/// setting, also where the filesystem distinguishes case.
#[test]
fn a_directory_replaced_by_a_file_of_another_case_is_not_supported() {
    for ignore_case in ["true", "false"] {
        let config = [("core.ignoreCase", ignore_case)];
        unsupported("'FOO' changes between a file and a directory", |format| {
            Repo::configured(
                format,
                &config,
                &[(File, "a", "a\n"), (File, "foo/bar", "bar\n")],
                &[(File, "a", "a\n"), (File, "FOO", "foo\n")],
            )
        });
        unsupported("'foo' changes between a file and a directory", |format| {
            Repo::configured(
                format,
                &config,
                &[(File, "a", "a\n"), (File, "Foo", "foo\n")],
                &[(File, "a", "a\n"), (File, "foo/bar", "bar\n")],
            )
        });
    }
}

/// With Force, a change between a file and a directory where the index has unmerged entries is
/// not supported. Safe refuses the unmerged index before.
#[test]
fn changes_between_files_and_directories_with_unmerged_entries_are_not_supported() {
    for format in Format::ALL {
        for (head, target) in [("a", "a/x"), ("a/x", "a")] {
            let repo = Repo::new(
                format,
                &[(File, "keep", "keep\n"), (File, head, "a\n")],
                &[(File, "keep", "keep\n"), (File, target, "x\n")],
            );
            let id = repo.git(&["rev-parse", &format!("HEAD:{head}")]);
            let stages: String = (1..=3)
                .map(|stage| format!("100644 {id} {stage}\t{head}\n"))
                .collect();
            repo.git(&["update-index", "--force-remove", head]);
            git::run_with(
                &repo.path,
                &["update-index", "--index-info"],
                stages.as_bytes(),
                &[],
            );
            refused(&repo, &repo.target_commit, Mode::Safe, false, |err| {
                matches!(err, checkout::Error::Unmerged)
            });
            refused(&repo, &repo.target_commit, Mode::Force, false, |err| {
                matches!(err, checkout::Error::Unsupported(message)
                    if message.contains("'a' changes between a file and a directory, and the \
                                         index has unmerged entries"))
            });
        }
    }
}

/// A directory in the way of a file that cannot be read is not taken for an empty one: the
/// checkout fails with `Error::Worktree` before anything is changed, in both modes.
#[cfg(unix)]
#[test]
fn unreadable_directories_in_the_way_of_a_file_fail_the_checkout() {
    use std::os::unix::fs::PermissionsExt;

    for format in Format::ALL {
        for mode in Mode::ALL {
            let repo = Repo::new(
                format,
                &[(File, "keep", "keep\n"), (File, "d/x", "x\n")],
                &[(File, "keep", "keep\n"), (File, "d", "d\n")],
            );
            repo.write("d/r/u", "untracked\n");
            let index_before = std::fs::read(repo.index_path()).expect("readable index");
            let before = Snapshot::take(&repo.path);
            let unreadable = repo.path.join("d/r");
            let set = |mode| {
                std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(mode))
                    .expect("change the permissions");
            };
            set(0o000);
            let result = checkout_with_gitperoxide(&repo.path, &repo.target_commit, mode, false);
            set(0o755);
            assert!(
                matches!(result, Err(checkout::Error::Worktree(_))),
                "{format:?} {mode:?}: {result:?}"
            );
            assert_eq!(
                std::fs::read(repo.index_path()).expect("readable index"),
                index_before,
                "{format:?} {mode:?}: the index changed"
            );
            assert_eq!(
                Snapshot::take(&repo.path),
                before,
                "{format:?} {mode:?}: the repository changed"
            );
        }
    }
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

/// A gitlink to a commit that is in no repository: its commit is never read.
#[test]
fn gitlinks_to_commits_that_are_not_in_the_repository() {
    let submodule = |format| match format {
        Format::Sha1 => "1".repeat(40),
        Format::Sha256 => "1".repeat(64),
    };
    compare_success(|format| {
        Repo::new(
            format,
            BASE,
            &[(File, "a", "a\n"), (Submodule, "other", &submodule(format))],
        )
    });
    compare_success(|format| {
        Repo::new(
            format,
            &[(File, "a", "a\n"), (Submodule, "other", &submodule(format))],
            BASE,
        )
    });
}

/// A `submodule.recurse` value that is not a boolean is refused with submodules, as git fails on
/// it; without submodules it does not matter.
#[test]
fn submodule_recurse_values_that_are_not_booleans_are_not_supported() {
    let submodule = |format| match format {
        Format::Sha1 => "1".repeat(40),
        Format::Sha256 => "1".repeat(64),
    };
    // Set once the repository is built, as git fails on it.
    let configured = |repo: Repo| {
        repo.git(&["config", "submodule.recurse", "sometimes"]);
        repo
    };
    unsupported("submodule.recurse value that is not a boolean", |format| {
        configured(Repo::new(
            format,
            BASE,
            &[(File, "a", "a\n"), (Submodule, "other", &submodule(format))],
        ))
    });
    for format in Format::ALL {
        for mode in Mode::ALL {
            let repo = configured(Repo::new(format, BASE, &[(File, "a", "a\n")]));
            checkout_with_gitperoxide(&repo.path, &repo.target_commit, mode, false)
                .expect("no submodules");
        }
    }
}

/// What [`checkout::Outcome`] counts for submodules: the directories created and removed, and
/// the kind of error of each directory that could not be removed.
#[test]
fn outcomes_count_the_directories_of_submodules() {
    use std::io::ErrorKind::{DirectoryNotEmpty, NotADirectory};
    /// Scenario, mode, files removed, files written, and what could not be removed.
    type Case = (
        &'static str,
        Mode,
        usize,
        usize,
        &'static [(&'static str, std::io::ErrorKind)],
    );
    let cases: &[Case] = &[
        ("rm_emptydir", Mode::Safe, 1, 0, &[]),
        ("rm_clone", Mode::Safe, 0, 0, &[("sub", DirectoryNotEmpty)]),
        ("rm_clone", Mode::Force, 0, 0, &[("sub", DirectoryNotEmpty)]),
        ("rm_file", Mode::Force, 0, 0, &[("sub", NotADirectory)]),
        ("rm_absent", Mode::Safe, 0, 0, &[]),
        ("add_absent", Mode::Safe, 0, 1, &[]),
        ("add_emptydir", Mode::Safe, 0, 0, &[]),
        ("chg_absent", Mode::Force, 0, 1, &[]),
        ("chg_emptydir", Mode::Safe, 0, 0, &[]),
        ("chg_clone_old", Mode::Safe, 0, 0, &[]),
        ("chg_file", Mode::Force, 0, 1, &[]),
    ];
    for format in Format::ALL {
        for &(id, mode, removed, written, not_removed) in cases {
            let context = format!("{id} {format:?} {mode:?}");
            let repo = local_changes::scenario(id).build(format);
            let outcome = checkout_with_gitperoxide(&repo.path, &repo.target_commit, mode, false)
                .unwrap_or_else(|err| panic!("{context}: {err}"));
            assert_eq!(outcome.files_removed, removed, "{context}: files_removed");
            assert_eq!(outcome.files_written, written, "{context}: files_written");
            let seen: Vec<(String, std::io::ErrorKind)> = outcome
                .not_removed
                .iter()
                .map(|err| (err.path.to_string(), err.error.kind()))
                .collect();
            let expected: Vec<(String, std::io::ErrorKind)> = not_removed
                .iter()
                .map(|&(path, kind)| (path.to_owned(), kind))
                .collect();
            assert_eq!(seen, expected, "{context}: not_removed");
        }
    }
}

/// An unmerged gitlink: Safe refuses the unmerged index, Force refuses the gitlink.
#[test]
fn unmerged_gitlinks_are_not_supported_with_force() {
    for format in Format::ALL {
        let ids = match format {
            Format::Sha1 => ["1", "2", "3"].map(|digit| digit.repeat(40)),
            Format::Sha256 => ["1", "2", "3"].map(|digit| digit.repeat(64)),
        };
        let setup = || {
            let repo = Repo::new(format, BASE, &[(File, "a", "a\n")]);
            let info: String = ids
                .iter()
                .enumerate()
                .map(|(stage, id)| format!("160000 {id} {}\tsub\n", stage + 1))
                .collect();
            git::run_with(
                &repo.path,
                &["update-index", "--index-info"],
                info.as_bytes(),
                &[],
            );
            repo
        };
        let repo = setup();
        refused(&repo, &repo.target_commit, Mode::Safe, false, |err| {
            matches!(err, checkout::Error::Unmerged)
        });
        let repo = setup();
        refused(&repo, &repo.target_commit, Mode::Force, false, |err| {
            matches!(err, checkout::Error::Unsupported(message)
                if message.contains("unmerged submodule 'sub'"))
        });
    }
}

/// gix #1783: a delayed process filter lost the executable bit. Filter drivers are not supported,
/// so such a checkout changes nothing.
#[cfg(unix)]
#[test]
fn executable_files_with_a_filter_are_not_supported() {
    unsupported(
        "'new', to which the filter driver 'anything' applies",
        |format| {
            Repo::configured(
                format,
                &[("filter.anything.process", "false")],
                BASE,
                &[
                    (File, ".gitattributes", "new filter=anything\n"),
                    (File, "a", "a\n"),
                    (Executable, "new", "new\n"),
                ],
            )
        },
    );
}

/// git does not read these files through a symbolic link, and gix may.
#[test]
fn symbolic_links_named_like_files_git_reads_are_not_supported() {
    for name in [
        ".gitattributes",
        ".gitignore",
        ".mailmap",
        "sub/.GITIGNORE",
        "x~1",
        "\u{e4}",
    ] {
        let config: &[(&str, &str)] = if cfg!(unix) {
            &[]
        } else {
            &[("core.symlinks", "false")]
        };
        unsupported("whose name starts with '.' or has '~'", |format| {
            Repo::configured(
                format,
                config,
                BASE,
                &[(File, "a", "a\n"), (Symlink, name, "a")],
            )
        });
        unsupported("whose name starts with '.' or has '~'", |format| {
            Repo::configured(
                format,
                config,
                &[(File, "a", "a\n"), (Symlink, name, "a")],
                BASE,
            )
        });
    }
}

/// A `.gitattributes` in the worktree that is a symbolic link, which gix would follow, also
/// where nothing is written to its directory.
#[cfg(unix)]
#[test]
fn gitattributes_links_in_the_worktree_are_not_supported() {
    for (link, reason) in [
        (
            "dir/.gitattributes",
            "'dir/.gitattributes' in the worktree is a symbolic link",
        ),
        (
            ".gitattributes",
            "'.gitattributes' in the worktree is a symbolic link",
        ),
    ] {
        unsupported(reason, |format| {
            let repo = Repo::new(
                format,
                BASE,
                &[
                    (File, "a", "a\n"),
                    (File, "dir/b", "b changed\n"),
                    (File, "dir/sub/c", "c\n"),
                ],
            );
            std::os::unix::fs::symlink("b", repo.path.join(link)).expect("create link");
            repo
        });
    }
    // Nothing is written to `dir`, or nothing at all.
    let a_changed: &[Entry<'_>] = &[
        (File, "a", "a changed\n"),
        (File, "dir/b", "b\n"),
        (File, "dir/sub/c", "c\n"),
    ];
    for target in [a_changed, BASE] {
        unsupported(
            "'dir/.gitattributes' in the worktree is a symbolic link",
            |format| {
                let repo = Repo::new(format, BASE, target);
                std::os::unix::fs::symlink("b", repo.path.join("dir/.gitattributes"))
                    .expect("create link");
                repo
            },
        );
    }
}

/// The target tree has a symbolic link out of the worktree and a file whose directory a
/// filesystem may store under the link's name: `A` and `a/x`, or `s` and `\u{17f}/x`, which APFS
/// folds together. Writing the file after the link would go through the link, even with
/// `core.ignoreCase` false. git checks the parents of each file it writes. `A` and `a` are
/// refused as a change between a file and a directory already; `\u{17f}` is not lowercased to
/// `s`, so only the check of written links refuses it.
#[cfg(unix)]
#[test]
fn links_that_may_be_the_directory_of_another_path_are_not_supported() {
    for (link, file, reason) in [
        ("A", "a/x", "'A' changes between a file and a directory"),
        (
            "s",
            "\u{17f}/x",
            "the symbolic link 's' and the directory '\u{17f}'",
        ),
    ] {
        for format in Format::ALL {
            for mode in Mode::ALL {
                let repo = Repo::configured(
                    format,
                    &[("core.ignoreCase", "false")],
                    &[(File, "keep", "keep\n")],
                    &[
                        (File, "keep", "keep\n"),
                        (Symlink, link, "../outside"),
                        (File, file, "x\n"),
                    ],
                );
                let outside = repo.path.with_file_name("outside");
                std::fs::create_dir(&outside).expect("create the directory outside");
                refused(
                    &repo,
                    &repo.target_commit,
                    mode,
                    false,
                    |err| matches!(err, checkout::Error::Unsupported(message) if message.contains(reason)),
                );
                assert_eq!(snapshot::worktree(&outside), Vec::new());
            }
        }
    }
}

/// git refuses symbolic links that a filesystem may take for `.gitmodules` ("invalid path")
/// and writes nothing; so does gitperoxide.
#[test]
fn symbolic_links_named_gitmodules_are_refused() {
    for format in Format::ALL {
        for mode in Mode::ALL {
            for (dir, name) in [
                ("", ".gitmodules"),
                ("", ".GITMODULES"),
                ("sub", ".gitmodules"),
            ] {
                let setup = || {
                    let repo = Repo::new(format, BASE, BASE);
                    let hash = |content: &[u8]| {
                        git::run_with(&repo.path, &["hash-object", "-w", "--stdin"], content, &[])
                    };
                    let mktree = |entries: String| {
                        git::run_with(&repo.path, &["mktree"], entries.as_bytes(), &[])
                    };
                    let link = format!("120000 blob {}\t{name}\n", hash(b"target"));
                    let a = format!("100644 blob {}\ta\n", hash(b"a\n"));
                    let tree = if dir.is_empty() {
                        mktree(format!("{a}{link}"))
                    } else {
                        let sub = mktree(link);
                        mktree(format!("{a}040000 tree {sub}\t{dir}\n"))
                    };
                    (repo, tree)
                };
                let (repo, tree) = setup();
                refused(&repo, &tree, mode, false, |err| {
                    matches!(err, checkout::Error::InvalidPath(_))
                });
                let (repo, tree) = setup();
                let before = Snapshot::take(&repo.path);
                let result = GitCli.checkout_tree(&repo.path, &tree, mode);
                assert!(
                    matches!(&result, CheckoutResult::Error(message) if message.contains("invalid path")),
                    "{name} {mode:?}: git {result:?}"
                );
                assert_eq!(Snapshot::take(&repo.path), before, "{name} {mode:?}: git");
            }
        }
    }
}

/// Off Unix, executable files and symbolic links are supported only with `core.fileMode` and
/// `core.symlinks` set to false.
#[cfg(not(unix))]
#[test]
fn executable_files_and_links_with_their_settings_on_are_not_supported() {
    /// Configuration to set, the kind of entry it refuses, and the reason in the error.
    type Case<'a> = (&'a [(&'a str, &'a str)], EntryKind, &'a str);
    let cases: [Case; 3] = [
        (
            &[("core.fileMode", "true")],
            Executable,
            "with core.fileMode true",
        ),
        (
            &[("core.symlinks", "true")],
            Symlink,
            "with core.symlinks true",
        ),
        (&[], Symlink, "without a core.symlinks setting"),
    ];
    for (config, kind, reason) in cases {
        unsupported(reason, |format| {
            let repo = Repo::configured(format, config, BASE, BASE);
            if config.is_empty() {
                // `git init` may have set it.
                git::output(&repo.path, &["config", "--unset", "core.symlinks"]);
            }
            let tree = git::tree(&repo.path, &[(File, "a", "a\n"), (kind, "new", "a")]);
            let head = repo.git(&["rev-parse", "HEAD"]);
            let commit = git::commit_tree(&repo.path, &tree, &[&head], "target");
            Repo {
                target_commit: commit,
                target_tree: tree,
                ..repo
            }
        });
    }
}

/// Off Unix, a real symbolic link at a tracked path or in the way of a new path is not
/// supported, whatever the entry's mode, and the directory it points to is unchanged (for the
/// new path, the regression of gix #2811 on Windows). Where symbolic links cannot be created,
/// the scenario is skipped.
#[cfg(windows)]
#[test]
fn real_links_in_the_worktree_are_not_supported_on_windows() {
    let config: &[(&str, &str)] = &[("core.symlinks", "false")];
    // Replace `path` by a link to the directory `outside` next to the worktree, which holds the
    // file `f`, and return that directory, or `None` if the link cannot be created.
    let link = |repo: &Repo, path: &str| -> Option<PathBuf> {
        let outside = repo.path.with_file_name("outside");
        std::fs::create_dir_all(&outside).expect("create the directory outside");
        std::fs::write(outside.join("f"), "outside\n").expect("write outside");
        let target = repo.path.join(path);
        std::fs::remove_file(&target).ok();
        std::os::windows::fs::symlink_dir(&outside, &target)
            .ok()
            .map(|()| outside)
    };
    let probe = Repo::configured(Format::Sha1, config, BASE, BASE);
    if link(&probe, "probe").is_none() {
        eprintln!("skipped: symbolic links cannot be created here");
        return;
    }
    let cases: [(&[Entry<'_>], &[Entry<'_>], &str, &str); 3] = [
        (
            BASE,
            &[
                (File, "a", "a changed\n"),
                (File, "dir/b", "b\n"),
                (File, "dir/sub/c", "c\n"),
            ],
            "a",
            "blocked in the worktree",
        ),
        (
            &[(File, "a", "a\n"), (Symlink, "l", "a")],
            &[(File, "a", "a changed\n"), (Symlink, "l", "a")],
            "l",
            "blocked in the worktree",
        ),
        (
            BASE,
            &[(File, "a", "a\n"), (File, "new", "new\n")],
            "new",
            "the symbolic link 'new' in the way of 'new'",
        ),
    ];
    for (head, target, path, reason) in cases {
        for format in Format::ALL {
            for mode in Mode::ALL {
                let repo = Repo::configured(format, config, head, target);
                let outside = link(&repo, path).expect("create link");
                let outside_before = snapshot::worktree(&outside);
                refused(
                    &repo,
                    &repo.target_commit,
                    mode,
                    false,
                    |err| matches!(err, checkout::Error::Unsupported(message) if message.contains(reason)),
                );
                assert_eq!(
                    snapshot::worktree(&outside),
                    outside_before,
                    "{path} {format:?} {mode:?}: the directory outside the worktree changed"
                );
            }
        }
    }
}

#[test]
fn changes_between_files_and_directories() {
    compare_success(|format| Repo::new(format, BASE, &[(File, "a/inside", "a\n")]));
    compare_success(|format| Repo::new(format, BASE, &[(File, "a", "a\n"), (File, "dir", "d\n")]));
}

/// Off Unix, a symbolic link in a directory at a new file's path is not supported, in both
/// modes, and the directory it points to is unchanged. Where symbolic links cannot be created,
/// the scenario is skipped.
#[cfg(windows)]
#[test]
fn links_in_directories_in_the_way_of_a_file_are_not_supported_on_windows() {
    let config: &[(&str, &str)] = &[("core.symlinks", "false")];
    let target: &[Entry<'_>] = &[(File, "a", "a\n"), (File, "new", "new\n")];
    for format in Format::ALL {
        for mode in Mode::ALL {
            let repo = Repo::configured(format, config, BASE, target);
            let outside = repo.path.with_file_name("outside");
            std::fs::create_dir_all(&outside).expect("create the directory outside");
            std::fs::write(outside.join("f"), "outside\n").expect("write outside");
            std::fs::create_dir(repo.path.join("new")).expect("create directory");
            let link = repo.path.join("new").join("l");
            if std::os::windows::fs::symlink_dir(&outside, &link).is_err() {
                eprintln!("skipped: symbolic links cannot be created here");
                return;
            }
            let outside_before = snapshot::worktree(&outside);
            refused(&repo, &repo.target_commit, mode, false, |err| {
                matches!(err, checkout::Error::Unsupported(message)
                    if message.contains("the symbolic link 'new/l'"))
            });
            assert_eq!(
                snapshot::worktree(&outside),
                outside_before,
                "{format:?} {mode:?}: the directory outside the worktree changed"
            );
        }
    }
}

/// Without `core.longPaths`, a directory at a new file's path with entries whose paths Git for
/// Windows cannot use is not supported, also with Safe, which would remove it if it holds
/// directories only. The worktree is compared with the standard library, which reaches such
/// paths, rather than with git.
#[cfg(windows)]
#[test]
fn long_paths_in_directories_in_the_way_of_a_file_are_not_supported_on_windows() {
    let long = ["d", "e", "f", "g", "h"]
        .map(|name| name.repeat(60))
        .join("/");
    let target: &[Entry<'_>] = &[(File, "a", "a\n"), (File, "new", "new\n")];
    for format in Format::ALL {
        for mode in Mode::ALL {
            let repo = Repo::new(format, BASE, target);
            let deep = repo.path.join("new").join(&long);
            std::fs::create_dir_all(&deep).expect("create directories");
            let index_before = std::fs::read(repo.index_path()).expect("readable index");
            let result = checkout_with_gitperoxide(&repo.path, &repo.target_commit, mode, false);
            assert!(
                matches!(&result, Err(checkout::Error::Unsupported(message))
                    if message.contains("too long for Windows without core.longPaths")),
                "{format:?} {mode:?}: {result:?}"
            );
            assert!(
                deep.is_dir(),
                "{format:?} {mode:?}: the directory was removed"
            );
            assert_eq!(
                std::fs::read(repo.index_path()).expect("readable index"),
                index_before,
                "{format:?} {mode:?}: the index changed"
            );
        }
    }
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

/// gix does not open such a repository. git built without Rust refuses to work in it
/// ("compatibility hash algorithm support requires Rust").
#[test]
fn repositories_with_a_compat_object_format_are_not_opened() {
    for format in Format::ALL {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        let other = match format {
            Format::Sha1 => "sha256",
            Format::Sha256 => "sha1",
        };
        repo.git(&["config", "core.repositoryFormatVersion", "1"]);
        repo.git(&["config", "extensions.compatObjectFormat", other]);
        let options = gitperoxide::gix::open::Options::isolated();
        let err = gitperoxide::gix::open_opts(&repo.path, options).expect_err("refused");
        assert!(format!("{err:?}").contains("compatObjectFormat"), "{err:?}");
    }
}

/// Conversions that gitperoxide does not make as git does. Scenarios with local changes check
/// the conversions that it makes (`co6_*`).
#[test]
fn conversions_are_not_supported() {
    for (attributes, config, reason) in [
        (
            "new ident\n",
            &[][..],
            "the 'ident' attribute of 'new', whose blob has '$Id:' in it",
        ),
        (
            "new working-tree-encoding=UTF-16\n",
            &[],
            "the 'working-tree-encoding' attribute of 'new'",
        ),
        (
            "new filter=anything\n",
            &[("filter.anything.smudge", "cat")],
            "'new', to which the filter driver 'anything' applies",
        ),
        (
            "new filter=anything\n",
            &[("filter.anything.required", "true")],
            "'new', to which the filter driver 'anything' applies",
        ),
    ] {
        unsupported(reason, |format| {
            Repo::configured(
                format,
                config,
                BASE,
                &[
                    (File, ".gitattributes", attributes),
                    (File, "a", "a\n"),
                    (File, "new", "new $Id: abc $\n"),
                ],
            )
        });
    }
}

/// git reads the attributes of an executable `.gitattributes` in the index too, which gix leaves
/// out.
#[test]
fn executable_gitattributes_apply() {
    // Off Unix, executable files are supported only with this setting.
    let config: &[(&str, &str)] = if cfg!(unix) {
        &[]
    } else {
        &[("core.fileMode", "false")]
    };
    let files = [(File, "new", "new\n"), (File, "dir/new", "new\n")];
    let root = (Executable, ".gitattributes", "* text eol=crlf\n");
    let nested = (Executable, "dir/.gitattributes", "* text eol=crlf\n");
    for (attributes, converted) in [
        (vec![root], ["new\r\n", "new\r\n"]),
        (vec![nested], ["new\n", "new\r\n"]),
        // The deeper one wins.
        (
            vec![root, (Executable, "dir/.gitattributes", "* -text\n")],
            ["new\r\n", "new\n"],
        ),
    ] {
        let target = [&files, attributes.as_slice()].concat();
        // Added with the files, and there before them. No other file is kept: those get another
        // size in the index where attributes change.
        let old = [(File, "old", "old\n")];
        for head in [old.to_vec(), [&old, attributes.as_slice()].concat()] {
            let setup = |format| Repo::configured(format, config, &head, &target);
            compare_success(setup);
            let repo = setup(Format::Sha1);
            checkout_with_gitperoxide(&repo.path, &repo.target_commit, Mode::Safe, false)
                .expect("checked out");
            for (path, content) in ["new", "dir/new"].into_iter().zip(converted) {
                let written = std::fs::read_to_string(repo.path.join(path)).expect("a file");
                assert_eq!(written, content, "{path}");
            }
            let entry = repo.git(&["ls-files", "-s", attributes[0].1]);
            assert!(entry.starts_with("100755 "), "the mode is kept: {entry}");
        }
    }
}

/// What an executable `.gitattributes` has is checked as that of any other.
#[test]
fn executable_gitattributes_that_name_a_driver_are_not_supported() {
    unsupported(
        "'new', to which the filter driver 'anything' applies",
        |format| {
            Repo::configured(
                format,
                &[
                    ("filter.anything.smudge", "cat"),
                    ("core.fileMode", if cfg!(unix) { "true" } else { "false" }),
                ],
                BASE,
                &[
                    (Executable, ".gitattributes", "new filter=anything\n"),
                    (File, "a", "a\n"),
                    (File, "new", "new\n"),
                ],
            )
        },
    );
}

/// git looks filter drivers up by their exact name, so a `filter` attribute that names a defined
/// driver in another case applies none, and the file is written as it is.
#[test]
fn filter_names_in_another_case_name_no_driver() {
    compare_success(|format| {
        Repo::configured(
            format,
            &[
                ("filter.lfs.smudge", "false"),
                ("filter.lfs.required", "true"),
            ],
            &[
                (File, ".gitattributes", "new filter=LFS\n"),
                (File, "a", "a\n"),
            ],
            &[
                (File, ".gitattributes", "new filter=LFS\n"),
                (File, "a", "a\n"),
                (File, "new", "new\n"),
            ],
        )
    });
}

/// Conversion settings that git fails on: gitperoxide refuses them, and neither changes anything.
/// Settings that git reads in another way than gix are checked by scenarios (`co6_*`).
#[test]
fn conversion_settings_that_git_fails_on_are_not_supported() {
    for (setting, shown) in [
        ("autocrlf = bogus", "core.autocrlf=bogus"),
        ("safecrlf = bogus", "core.safecrlf=bogus"),
        ("autocrlf = 3000000000", "core.autocrlf=3000000000"),
        ("safecrlf = 3000000000", "core.safecrlf=3000000000"),
        ("attributesFile", "core.attributesFile without a value"),
        (
            "attributesFile = ~no-such-user-here/x\n\tattributesFile = x",
            "core.attributesFile=~no-such-user-here/x",
        ),
    ] {
        for format in Format::ALL {
            for mode in Mode::ALL {
                let repo = Repo::new(format, BASE, &[(File, "a", "a\nchanged\n")]);
                let mut config = std::fs::read_to_string(repo.path.join(".git/config"))
                    .expect("read the configuration");
                config.push_str(&format!("[core]\n\t{setting}\n"));
                std::fs::write(repo.path.join(".git/config"), config)
                    .expect("write the configuration");
                // git fails to read the configuration from now on.
                let index_path = repo.path.join(".git").join("index");
                let index_before = std::fs::read(&index_path).expect("read the index");
                let worktree_before = snapshot::worktree(&repo.path);
                let args: &[&str] = match mode {
                    Mode::Safe => &["read-tree", "-m", "-u", "HEAD", &repo.target_commit],
                    Mode::Force => &["read-tree", "--reset", "-u", &repo.target_commit],
                };
                let git = git::output(&repo.path, args);
                assert!(
                    !git.status.success(),
                    "{shown} {format:?} {mode:?}: git succeeded"
                );
                let ours = checkout_with_gitperoxide(&repo.path, &repo.target_commit, mode, false);
                assert!(
                    matches!(&ours, Err(checkout::Error::Unsupported(message))
                        if message.contains(shown)),
                    "{shown} {format:?} {mode:?}: {ours:?}"
                );
                assert_eq!(
                    std::fs::read(&index_path).ok(),
                    Some(index_before),
                    "{shown} {format:?} {mode:?}: the index changed"
                );
                assert_eq!(
                    snapshot::worktree(&repo.path),
                    worktree_before,
                    "{shown} {format:?} {mode:?}: the worktree changed"
                );
            }
        }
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

/// The worktree still has the file while the checkout is checked, but git writes without it. A
/// removal with writes elsewhere only is checked by `co6_remove_dir_attributes_outside`.
#[test]
fn removing_gitattributes_while_writing_below_is_not_supported() {
    unsupported(
        "removing 'dir/.gitattributes' while writing 'dir/b'",
        |format| {
            Repo::new(
                format,
                &[
                    (File, "a", "a\n"),
                    (File, "dir/b", "b\n"),
                    (File, "dir/.gitattributes", "* -text\n"),
                ],
                &[(File, "a", "a\n"), (File, "dir/b", "b\nchanged\n")],
            )
        },
    );
}

/// `info/attributes` takes precedence over the `.gitattributes` files.
#[test]
fn info_attributes_take_precedence() {
    compare_success(|format| {
        let target = [
            (File, ".gitattributes", "*.txt -text\n*.raw text eol=crlf\n"),
            (File, "a.txt", "a\n"),
            (File, "b.raw", "b\n"),
            (File, "c", "c\n"),
        ];
        let repo = Repo::new(format, BASE, &target);
        repo.write(".git/info/attributes", "*.txt text eol=crlf\n*.raw -text\n");
        repo
    });
}

/// A linked worktree uses the `info/attributes` of the repository it belongs to.
#[test]
fn linked_worktrees_use_the_info_attributes_of_the_main_repository() {
    compare_success(|format| {
        let main = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        main.write(".git/info/attributes", "a text eol=crlf\n");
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
        Repo {
            path: linked,
            ..main
        }
    });
}

/// `info/attributes` can be a symbolic link to a tracked file. Which rules git applies if the
/// checkout changes that file depends on the order of the paths.
#[cfg(unix)]
#[test]
fn files_that_info_attributes_leads_to_are_not_changed() {
    let crlf = "*.txt text eol=crlf\n";
    for name in ["attrs", "zattrs"] {
        for rules in [Some("*.txt text eol=lf\n"), None, Some(crlf)] {
            let setup = |format| {
                let head = [(File, "f.txt", "one\n"), (File, name, crlf)];
                let mut target = vec![(File, "f.txt", "two\n")];
                target.extend(rules.map(|rules| (File, name, rules)));
                let repo = Repo::new(format, &head, &target);
                let info = repo.path.join(".git/info");
                std::fs::create_dir_all(&info).expect("create a directory");
                std::os::unix::fs::symlink(Path::new("../..").join(name), info.join("attributes"))
                    .expect("create a symbolic link");
                repo
            };
            if rules == Some(crlf) {
                compare_success(setup);
            } else {
                unsupported("info/attributes", setup);
            }
        }
    }
}

/// git and gix read a file with lines that are too long differently.
#[test]
fn info_attributes_with_long_lines_are_not_supported() {
    let long = format!("a{} text\n", "x".repeat(2100));
    unsupported("info", |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "changed\n")]);
        repo.write(".git/info/attributes", &long);
        repo
    });
}

/// An attribute `ident` with a value expands nothing.
#[test]
fn ident_with_a_value_does_not_apply() {
    compare_success(|format| {
        let target = [
            (File, ".gitattributes", "new ident=x\n"),
            (File, "new", "new $Id: abc $ $Id$\n"),
        ];
        Repo::new(format, BASE, &target)
    });
}

/// Objects that git packs while the application has the repository open are found at once, also
/// right after another object was looked for in vain.
#[test]
fn objects_packed_by_another_process_are_found() {
    for format in Format::ALL {
        let repo = Repo::new(format, BASE, BASE);
        let mut opened = open(&repo.path);
        // However long the test takes, `opened` itself does not look for new packs.
        opened.objects.refresh = gitperoxide::gix::odb::store::RefreshMode::AfterDuration(
            std::time::Duration::from_secs(3600),
        );
        let none = gitperoxide::gix::ObjectId::null(opened.object_hash());
        assert!(!opened.has_object(none).expect("looked for"));
        let tree = git::tree(&repo.path, &[(File, "a", "packed\n")]);
        let commit = git::commit_tree(&repo.path, &tree, &[&repo.head_commit()], "packed");
        repo.git(&["update-ref", "refs/heads/packed", &commit]);
        repo.git(&["repack", "-a", "-d", "-q"]);
        let target = gitperoxide::gix::ObjectId::from_hex(commit.as_bytes()).expect("an id");
        assert!(!opened.has_object(target).expect("looked for"));
        checkout::tree(&opened, target, checkout::Mode::Safe)
            .execute(
                &mut gitperoxide::gix::progress::Discard,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("checked out");
        let content = std::fs::read_to_string(repo.path.join("a")).expect("read a file");
        assert_eq!(content, "packed\n");
    }
}

/// A file that cannot be read counts as changed. If its metadata does not tell that it is
/// unchanged, as it is as new as the index, the index says so.
#[cfg(unix)]
#[test]
fn files_that_cannot_be_read_are_marked_in_the_index() {
    use std::os::unix::fs::PermissionsExt;

    for racy in [false, true] {
        let size = [true, false].map(|by_git| {
            let config = &[("core.trustCTime", "false")];
            let target = [
                (File, "a", "a\n"),
                (File, "dir/b", "new\n"),
                (File, "dir/sub/c", "c\n"),
            ];
            let repo = Repo::configured(Format::Sha1, config, BASE, &target);
            let file = repo.path.join("a");
            let now = std::time::SystemTime::now();
            let offset = std::time::Duration::from_secs(60);
            let time = if racy { now + offset } else { now - offset };
            std::fs::File::options()
                .write(true)
                .open(&file)
                .and_then(|file| file.set_modified(time))
                .expect("set the time");
            repo.git(&["update-index", "--refresh"]);
            std::fs::set_permissions(&file, PermissionsExt::from_mode(0o0)).expect("set the mode");
            if std::fs::read(&file).is_ok() {
                // Permissions do not apply to root.
                return None;
            }
            if by_git {
                repo.git(&["read-tree", "-m", "-u", "HEAD", &repo.target_commit]);
            } else {
                checkout_with_gitperoxide(&repo.path, &repo.target_commit, Mode::Safe, false)
                    .expect("checked out");
            }
            let entry = repo.git(&["ls-files", "--debug", "a"]);
            let size = entry.lines().find(|line| line.contains("size:"));
            Some(size.expect("a size").to_owned())
        });
        assert_eq!(size[0], size[1], "racy: {racy}");
        if let Some(size) = &size[0] {
            assert_eq!(size.contains("size: 0"), racy, "{size}");
        }
    }
}

/// Nothing is written or removed below a junction, and the checkout fails before it changes
/// anything.
#[cfg(windows)]
#[test]
fn files_below_a_junction_are_not_touched() {
    let changed: &[Entry<'_>] = &[(File, "a", "new\n"), (File, "dir/b", "new\n")];
    let removed: &[Entry<'_>] = &[(File, "a", "new\n")];
    for target in [changed, removed] {
        let head = [(File, "a", "a\n"), (File, "dir/b", "b\n")];
        for mode in Mode::ALL {
            let repo = Repo::new(Format::Sha1, &head, target);
            let outside = repo.path.with_file_name("outside");
            std::fs::rename(repo.path.join("dir"), &outside).expect("move the directory");
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J", "dir", "..\\outside"])
                .current_dir(&repo.path)
                .output()
                .expect("run mklink");
            assert!(made.status.success(), "{made:?}");
            refused(&repo, &repo.target_commit, mode, false, |err| {
                matches!(err, checkout::Error::Unsupported(_))
            });
            let content = std::fs::read_to_string(outside.join("b")).expect("read a file");
            assert_eq!(content, "b\n");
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

/// Safe refuses to lose the untracked file in the directory, as git does; Force removes it.
#[test]
fn untracked_directories_at_new_file_paths() {
    let setup = |format| {
        let repo = Repo::new(format, BASE, &[(File, "a", "a\n"), (File, "new", "new\n")]);
        repo.write("new/inside", "untracked\n");
        repo
    };
    for format in Format::ALL {
        let target = |repo: &Repo| repo.target_commit.clone();
        assert_eq!(
            compare(format, Mode::Safe, setup, target),
            CheckoutResult::LocalChanges(vec![(WouldLoseUntrackedFiles, "new".to_owned())])
        );
        assert_eq!(
            compare(format, Mode::Force, setup, target),
            CheckoutResult::Ok {
                not_removed: Vec::new()
            }
        );
    }
}

/// A staged file that is kept, and a new path of the target that the filesystem treats as the
/// same path. The kept file is missing from the worktree, so that nothing is in the new path's
/// way.
#[test]
fn kept_and_new_paths_that_the_filesystem_treats_as_one_are_not_supported() {
    for format in Format::ALL {
        let repo = Repo::configured(
            format,
            &[("core.ignoreCase", "true")],
            BASE,
            &[(File, "a", "a\n"), (File, "foo", "foo\n")],
        );
        repo.write("Foo", "staged\n");
        repo.git(&["add", "Foo"]);
        std::fs::remove_file(repo.path.join("Foo")).expect("remove file");
        refused(&repo, &repo.target_commit, Mode::Safe, false, |err| {
            matches!(err, checkout::Error::Unsupported(message)
                if message.contains("the index after the checkout has both 'Foo' and 'foo'"))
        });
    }
}

// Scenarios with local changes, built by `local_changes`. Each runs with both drivers from the
// same initial state.

/// The outcome of a checkout, as compared between git and gitperoxide.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Ok,
    /// Refused because of local changes: the kind and path git reports, or the first that
    /// gitperoxide reports.
    Refused(Refusal, String),
    Unmerged,
    /// gitperoxide only.
    Unsupported,
    /// Failed while changing the worktree, or while examining it.
    Failed,
}

fn seen(result: &CheckoutResult) -> Seen {
    match result {
        CheckoutResult::Ok { .. } => Seen::Ok,
        CheckoutResult::LocalChanges(changes) => {
            let (refusal, path) = changes.first().expect("at least one change").clone();
            Seen::Refused(refusal, path)
        }
        CheckoutResult::Unmerged => Seen::Unmerged,
        CheckoutResult::Unsupported(_) => Seen::Unsupported,
        CheckoutResult::Error(_) | CheckoutResult::WriteFailed { .. } => Seen::Failed,
        other => panic!("not a result of checking out a tree: {other:?}"),
    }
}

fn refusal(refusal: Refusal, path: &str) -> Seen {
    Seen::Refused(refusal, path.to_owned())
}

/// What to expect of git and gitperoxide in one mode.
enum Expect {
    /// Both have this outcome, and leave the same state behind.
    Both(Seen),
    /// An intended difference: git has the first outcome, gitperoxide the second. gitperoxide
    /// refuses more than git, loses nothing where git refuses, or removes less than git.
    Differ(Seen, Seen),
    /// Both stop at an entry of a directory in the way of a file that cannot be removed. git has
    /// written the files before that directory in the order of the index; gitperoxide writes
    /// none, and removes nothing that git does not remove. The scenarios need permissions that
    /// only Unix has.
    #[cfg_attr(not(unix), allow(dead_code))]
    Stops,
}

/// What a checkout left behind, captured in an order that does not change the index: the index
/// bytes, `ls-files`, and the comparison of index entries with their files come first, and
/// `git write-tree`, which writes the index, last.
struct Run {
    result: CheckoutResult,
    index_before: Option<Vec<u8>>,
    index_after: Option<Vec<u8>>,
    lock_left: bool,
    before: Snapshot,
    after: Snapshot,
    stat_mismatches: Vec<String>,
    smudged: Vec<String>,
    identities_before: std::collections::BTreeMap<String, snapshot::FileIdentity>,
    identities_after: std::collections::BTreeMap<String, snapshot::FileIdentity>,
    outside_before: (Vec<snapshot::Item>, std::collections::BTreeMap<String, u64>),
    outside_after: (Vec<snapshot::Item>, std::collections::BTreeMap<String, u64>),
    /// The nested repositories and `.git/modules`, right before and after the checkout.
    repositories_before: std::collections::BTreeMap<String, snapshot::RepositoryEntry>,
    repositories_after: std::collections::BTreeMap<String, snapshot::RepositoryEntry>,
    /// The inode and ctime of the directories at the gitlinks' paths of `HEAD`, the index and the
    /// target tree, right before and after the checkout.
    gitlink_dirs_before: std::collections::BTreeMap<String, (u64, i128)>,
    gitlink_dirs_after: std::collections::BTreeMap<String, (u64, i128)>,
    /// For a checkout that succeeded: whether `git diff` finds the worktree matches the index.
    worktree_matches_index: bool,
    /// For a checkout that succeeded: `git write-tree`.
    tree: Option<String>,
    target_tree: String,
}

/// The paths of the gitlinks of `HEAD` (if any), the index (any stage) and `target`.
fn gitlink_paths(repo: &Path, target: &str) -> std::collections::BTreeSet<String> {
    let listings = [
        git::output(repo, &["ls-tree", "-r", "-z", "HEAD"]),
        git::output(repo, &["ls-files", "-s", "-z"]),
        git::output(repo, &["ls-tree", "-r", "-z", target]),
    ];
    let mut paths = std::collections::BTreeSet::new();
    for listed in listings {
        for entry in listed.stdout.split(|&byte| byte == 0) {
            let entry = String::from_utf8_lossy(entry);
            if let Some((meta, path)) = entry.split_once('\t')
                && meta.starts_with("160000 ")
            {
                paths.insert(path.to_owned());
            }
        }
    }
    paths
}

/// The inode and ctime of the directories (not symbolic links) at `paths`.
fn directory_identities(
    repo: &Path,
    paths: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeMap<String, (u64, i128)> {
    paths
        .iter()
        .filter_map(|path| {
            let metadata = std::fs::symlink_metadata(repo.join(path)).ok()?;
            metadata
                .is_dir()
                .then(|| (path.clone(), snapshot::inode_and_ctime(&metadata)))
        })
        .collect()
}

fn run_scenario(driver: &dyn Driver, id: &str, format: Format, mode: Mode) -> Run {
    let repo = local_changes::scenario(id).build(format);
    let read_index = || std::fs::read(repo.index_path()).ok();
    let index_before = read_index();
    let before = Snapshot::take(&repo.path);
    let identities_before = snapshot::file_identities(&repo.path);
    let outside = || {
        (
            snapshot::worktree(&repo.outside),
            snapshot::inodes(&repo.outside),
        )
    };
    let outside_before = outside();

    let gitlinks = gitlink_paths(&repo.path, &repo.target_commit);
    let gitlink_dirs = || directory_identities(&repo.path, &gitlinks);
    let gitlink_dirs_before = gitlink_dirs();
    let repositories_before = snapshot::repositories(&repo.path);
    let result = driver.checkout_tree(&repo.path, &repo.target_commit, mode);
    let repositories_after = snapshot::repositories(&repo.path);
    let gitlink_dirs_after = gitlink_dirs();

    let index_after = read_index();
    let mut lock = repo.index_path().into_os_string();
    lock.push(".lock");
    let lock_left = std::path::Path::new(&lock).exists();
    let after = Snapshot::take(&repo.path);
    let stat_mismatches = snapshot::stat_mismatches_of_unchanged_files(&repo.path);
    let smudged = snapshot::smudged_entries(&repo.path);
    let identities_after = snapshot::file_identities(&repo.path);
    let outside_after = outside();
    let succeeded = matches!(result, CheckoutResult::Ok { .. });
    let worktree_matches_index = succeeded
        && git::output(&repo.path, &["--no-optional-locks", "diff", "--quiet"])
            .status
            .success();
    let tree = succeeded.then(|| repo.git(&["write-tree"]));
    Run {
        result,
        index_before,
        index_after,
        lock_left,
        before,
        after,
        stat_mismatches,
        smudged,
        identities_before,
        identities_after,
        outside_before,
        outside_after,
        repositories_before,
        repositories_after,
        gitlink_dirs_before,
        gitlink_dirs_after,
        worktree_matches_index,
        tree,
        target_tree: repo.target_tree.clone(),
    }
}

impl Run {
    /// Whether the checkout wrote, removed or replaced a `.gitattributes`, or `attrs`, the global
    /// attribute file of some scenarios, in the index or the worktree. Kept entries are then
    /// smudged more than git smudges them.
    fn changes_attributes(&self) -> bool {
        let is_attributes =
            |path: &str| path == "attrs" || path.rsplit('/').next() == Some(".gitattributes");
        let entries = |snapshot: &Snapshot| -> Vec<String> {
            snapshot
                .index
                .lines()
                .filter(|line| {
                    line.split_once('\t')
                        .is_some_and(|(_, path)| is_attributes(path))
                })
                .map(str::to_owned)
                .collect()
        };
        let files = |snapshot: &Snapshot| -> Vec<snapshot::Item> {
            snapshot
                .worktree
                .iter()
                .filter(|item| is_attributes(&item.path))
                .cloned()
                .collect()
        };
        entries(&self.before) != entries(&self.after) || files(&self.before) != files(&self.after)
    }

    /// Check that nothing changed.
    fn unchanged(&self, context: &str) {
        assert!(!self.lock_left, "{context}: the index lock was left behind");
        assert_eq!(
            self.index_after, self.index_before,
            "{context}: the index changed"
        );
        assert_eq!(self.after, self.before, "{context}: the repository changed");
        assert_eq!(
            self.identities_after, self.identities_before,
            "{context}: files were touched"
        );
    }

    /// For gitperoxide after a checkout that succeeded: index entries of unchanged files record
    /// the file's metadata, and files whose content and index entry did not change were not
    /// touched.
    fn check_metadata(&self, context: &str) {
        self.check_metadata_beside(context, None);
    }

    /// Like [`Run::check_metadata`], leaving out the entries whose metadata `git` left outdated
    /// too: a file that git compares as changed because its size differs, although it converts
    /// to the blob, or one that only a filter driver could compare.
    fn check_metadata_beside(&self, context: &str, git: Option<&Run>) {
        let path_of = |mismatch: &str| mismatch.split(": index ").next().map(str::to_owned);
        let outdated_by_git: Vec<String> = git
            .map(|git| {
                git.stat_mismatches
                    .iter()
                    .filter_map(|m| path_of(m))
                    .collect()
            })
            .unwrap_or_default();
        // A smudged entry records no size, so that the file is compared by content.
        let mismatches: Vec<&String> = self
            .stat_mismatches
            .iter()
            .filter(|mismatch| {
                let path = path_of(mismatch).unwrap_or_default();
                !self.smudged.contains(&path) && !outdated_by_git.contains(&path)
            })
            .collect();
        assert_eq!(
            mismatches,
            Vec::<&String>::new(),
            "{context}: index entries and files disagree"
        );
        let contents =
            |snapshot: &Snapshot| -> std::collections::HashMap<String, snapshot::ItemKind> {
                snapshot
                    .worktree
                    .iter()
                    .map(|item| (item.path.clone(), item.kind.clone()))
                    .collect()
            };
        let entries = |snapshot: &Snapshot, path: &str| -> Vec<String> {
            snapshot
                .index
                .lines()
                .filter(|line| line.split_once('\t').is_some_and(|(_, p)| p == path))
                .map(str::to_owned)
                .collect()
        };
        let (before, after) = (contents(&self.before), contents(&self.after));
        for (path, identity) in &self.identities_before {
            let untouched = before.get(path) == after.get(path)
                && entries(&self.before, path) == entries(&self.after, path);
            if untouched {
                assert_eq!(
                    self.identities_after.get(path),
                    Some(identity),
                    "{context}: '{path}' was touched"
                );
            }
        }
    }
}

/// Run the scenario `id` with git and gitperoxide in both formats and modes, and check the
/// expectations of each mode.
fn local(id: &str, safe: Expect, force: Expect) {
    for format in Format::ALL {
        for (mode, expect) in [(Mode::Safe, &safe), (Mode::Force, &force)] {
            let context = format!("{id} {format:?} {mode:?}");
            let git = run_scenario(&GitCli, id, format, mode);
            let ours = run_scenario(&Gitperoxide, id, format, mode);
            for (run, name) in [(&git, "git"), (&ours, "gitperoxide")] {
                assert_eq!(
                    run.outside_after, run.outside_before,
                    "{context} {name}: the directory outside the worktree changed"
                );
            }
            // git changes submodules in some scenarios that gitperoxide refuses.
            assert_eq!(
                ours.repositories_after, ours.repositories_before,
                "{context} gitperoxide: a nested repository or .git/modules changed"
            );
            // The directory at a submodule's path that git leaves untouched (same inode and
            // ctime) is left untouched by gitperoxide too, not made anew. Both make it anew
            // where it is emptied by removing files.
            for (path, identity) in &git.gitlink_dirs_after {
                if git.gitlink_dirs_before.get(path) == Some(identity) {
                    assert_eq!(
                        ours.gitlink_dirs_after.get(path),
                        ours.gitlink_dirs_before.get(path),
                        "{context} gitperoxide: the directory of '{path}' was made anew"
                    );
                }
            }
            let (seen_git, seen_ours) = (seen(&git.result), seen(&ours.result));
            match expect {
                Expect::Both(expected) => {
                    assert_eq!(&seen_git, expected, "{context}: git, {:?}", git.result);
                    assert_eq!(
                        &seen_ours, expected,
                        "{context}: gitperoxide, {:?}",
                        ours.result
                    );
                    if seen_ours == Seen::Ok {
                        assert_eq!(ours.result, git.result, "{context}");
                        if UNSTABLE_STATUS.contains(&id) {
                            let without_status = |run: &Run| Snapshot {
                                status: String::new(),
                                ..run.after.clone()
                            };
                            assert_eq!(
                                without_status(&ours),
                                without_status(&git),
                                "{context}: the states differ"
                            );
                        } else {
                            assert_eq!(ours.after, git.after, "{context}: the states differ");
                        }
                        if git.changes_attributes() {
                            for path in &git.smudged {
                                assert!(
                                    ours.smudged.contains(path),
                                    "{context}: '{path}' smudged by git only, {:?}",
                                    ours.smudged
                                );
                            }
                        } else {
                            assert_eq!(ours.smudged, git.smudged, "{context}: smudged entries");
                        }
                        assert_eq!(ours.tree, git.tree, "{context}: write-tree");
                        ours.check_metadata_beside(&context, Some(&git));
                    } else {
                        git.unchanged(&format!("{context} git"));
                        ours.unchanged(&format!("{context} gitperoxide"));
                    }
                }
                Expect::Differ(expected_git, expected_ours) => {
                    assert_eq!(&seen_git, expected_git, "{context}: git, {:?}", git.result);
                    assert_eq!(
                        &seen_ours, expected_ours,
                        "{context}: gitperoxide, {:?}",
                        ours.result
                    );
                    if seen_ours == Seen::Ok {
                        assert_eq!(ours.tree.as_ref(), Some(&ours.target_tree), "{context}");
                        assert!(ours.worktree_matches_index, "{context}: worktree differs");
                        ours.check_metadata(&context);
                    } else {
                        ours.unchanged(&format!("{context} gitperoxide"));
                    }
                    // git may stop halfway; what it left is not compared.
                    if seen_git != Seen::Ok && seen_git != Seen::Failed {
                        git.unchanged(&format!("{context} git"));
                    }
                }
                Expect::Stops => stops(&context, &git, &ours),
            }
        }
    }
}

/// Check what [`Expect::Stops`] says.
fn stops(context: &str, git: &Run, ours: &Run) {
    assert!(
        matches!(&git.result, CheckoutResult::Error(message) if message.contains("cannot unlink")),
        "{context}: git, {:?}",
        git.result
    );
    // git: "error: cannot unlink 'd/r/u': Permission denied"; gitperoxide fails at the same
    // entry.
    let unlinked = match &git.result {
        CheckoutResult::Error(message) => message
            .split("cannot unlink '")
            .nth(1)
            .and_then(|rest| rest.split('\'').next())
            .map(str::to_owned),
        _ => None,
    }
    .unwrap_or_else(|| panic!("{context}: git names no path, {:?}", git.result));
    assert!(
        matches!(&ours.result, CheckoutResult::WriteFailed { failed, .. }
            if failed.contains(&unlinked)),
        "{context}: gitperoxide, {:?}, git failed at '{unlinked}'",
        ours.result
    );
    for (run, name) in [(git, "git"), (ours, "gitperoxide")] {
        assert!(
            !run.lock_left,
            "{context} {name}: the index lock was left behind"
        );
        assert_eq!(
            run.index_after, run.index_before,
            "{context} {name}: the index changed"
        );
    }
    for item in &ours.after.worktree {
        assert!(
            ours.before.worktree.contains(item),
            "{context}: gitperoxide wrote {item:?}"
        );
    }
    // Entries of the worktree that are gone or changed: a directory that git replaced by a
    // file is gone, as is a file that git wrote again.
    let removed = |run: &Run| -> Vec<snapshot::Item> {
        run.before
            .worktree
            .iter()
            .filter(|item| !run.after.worktree.contains(item))
            .cloned()
            .collect()
    };
    let (removed_by_git, removed_by_ours) = (removed(git), removed(ours));
    for item in &removed_by_ours {
        assert!(
            removed_by_git.contains(item),
            "{context}: gitperoxide removed {item:?}, which git left"
        );
    }
    // The files of the paths the target removes come first, and are gone after both.
    let gone = |run: &Run, path: &str| !run.after.worktree.iter().any(|item| item.path == path);
    let tracked = git
        .before
        .index
        .lines()
        .filter_map(|line| line.split_once('\t').map(|(_, path)| path));
    for path in tracked.filter(|path| gone(git, path)) {
        assert!(
            gone(ours, path),
            "{context}: gitperoxide did not remove '{path}'"
        );
    }
}

/// Scenarios whose `git status` right after the checkout depends on whether a file's entry is
/// racily clean, which depends on the second: blobs that a conversion does not give back, such as
/// CRLF in a blob for `text eol=crlf`. The index and the worktree are compared all the same.
///
/// In `co6_text_crlf_blob`, the file `a` that both write has the blob `l1\r\nl2\r\n`, which
/// `text eol=crlf` stores as `l1\nl2\n`. Where the entry that git or gitperoxide writes records a
/// modification time in the second of the index, `git status` compares the content and shows
/// ` M a`; where the index is written in a later second, it trusts the metadata and shows
/// nothing. The two runs are separate builds, so one may cross a second and the other not. Runs
/// on macOS have not shown it, but nothing in the scenario keeps it from happening.
///
/// Hiding a change is found by comparing `git status` only, so the scenarios whose status is not
/// compared are kept to this one.
const UNSTABLE_STATUS: &[&str] = &["co6_text_crlf_blob"];

use Expect::{Both, Differ};
use Refusal::{
    NotUpToDate, UntrackedWouldBeOverwritten, UntrackedWouldBeRemoved, WouldLoseUntrackedFiles,
    WouldOverwrite,
};
use Seen::Unsupported;

fn ok() -> Expect {
    Both(Seen::Ok)
}

fn both_refuse(kind: Refusal, path: &str) -> Expect {
    Both(refusal(kind, path))
}

/// An intended difference: git succeeds, gitperoxide refuses as unsupported.
fn ours_unsupported() -> Expect {
    Differ(Seen::Ok, Unsupported)
}

/// git fails, gitperoxide refuses as unsupported.
fn git_fails_ours_unsupported() -> Expect {
    Differ(Seen::Failed, Unsupported)
}

/// `expect` where the filesystem folds case, as APFS folds `SUB` and `sub`, or `\u{17f}` and
/// `s`, and success elsewhere, where the names are different.
fn on_folding(expect: Expect) -> Expect {
    if filesystem_ignores_case() {
        expect
    } else {
        ok()
    }
}

/// Tests for scenarios, by id, with the expectation for Safe and for Force.
macro_rules! scenarios {
    ($($(#[$meta:meta])* $name:ident: $id:literal => $safe:expr, $force:expr;)*) => {
        $(
            #[test]
            $(#[$meta])*
            fn $name() {
                local($id, $safe, $force);
            }
        )*

        const TESTED_SCENARIOS: &[&str] = &[$($id),*];
    };
}

#[test]
fn every_scenario_is_tested() {
    let mut all: Vec<&str> = local_changes::all()
        .iter()
        .map(|scenario| scenario.id)
        .collect();
    let mut tested = TESTED_SCENARIOS.to_vec();
    #[cfg(not(unix))]
    tested.retain(|id| all.contains(id));
    all.sort_unstable();
    tested.sort_unstable();
    assert_eq!(all, tested);
}

scenarios! {
    // Conversions: where the attributes come from.
    co6_add_attributes: "co6_add_attributes" => ok(), ok();
    co6_change_attributes: "co6_change_attributes" => ok(), ok();
    // With Force, the staged `.gitattributes` is removed while `a` is written below it.
    co6_staged_attributes: "co6_staged_attributes" => ok(), Differ(Seen::Ok, Unsupported);
    co6_worktree_attributes: "co6_worktree_attributes" => ok(), ok();
    co6_untracked_attributes: "co6_untracked_attributes" => ok(), ok();
    co6_ignored_attributes: "co6_ignored_attributes" => ok(), ok();
    co6_nested_attributes: "co6_nested_attributes" => ok(), ok();
    co6_remove_dir_attributes_outside: "co6_remove_dir_attributes_outside" => ok(), ok();
    co6_attributes_change_unchanged_file: "co6_attributes_change_unchanged_file" => ok(), ok();
    // Conversions: configuration and attributes.
    co6_autocrlf_true: "co6_autocrlf_true" => ok(), ok();
    co6_autocrlf_input: "co6_autocrlf_input" => ok(), ok();
    co6_eol_crlf: "co6_eol_crlf" => ok(), ok();
    co6_eol_lf: "co6_eol_lf" => ok(), ok();
    co6_eol_crlf_without_text: "co6_eol_crlf_without_text" => ok(), ok();
    co6_text_native: "co6_text_native" => ok(), ok();
    co6_text_auto_crlf_blob: "co6_text_auto_crlf_blob" => ok(), ok();
    co6_text_auto_lf_blob: "co6_text_auto_lf_blob" => ok(), ok();
    co6_text_auto_nul_blob: "co6_text_auto_nul_blob" => ok(), ok();
    co6_crlf_attribute: "co6_crlf_attribute" => ok(), ok();
    co6_crlf_unset: "co6_crlf_unset" => ok(), ok();
    co6_text_unset: "co6_text_unset" => ok(), ok();
    co6_text_crlf_blob: "co6_text_crlf_blob" => ok(), ok();
    co6_ident: "co6_ident" => ok(), ok();
    co6_ident_crlf: "co6_ident_crlf" => ok(), ok();
    co6_filter_undefined: "co6_filter_undefined" => ok(), ok();
    co6_filter_without_value: "co6_filter_without_value" => ok(), ok();
    co6_filter_unset: "co6_filter_unset" => ok(), ok();
    co6_autocrlf_yes: "co6_autocrlf_yes" => ok(), ok();
    co6_autocrlf_off: "co6_autocrlf_off" => ok(), ok();
    co6_autocrlf_2: "co6_autocrlf_2" => ok(), ok();
    co6_autocrlf_minus_1: "co6_autocrlf_minus_1" => ok(), ok();
    co6_autocrlf_empty: "co6_autocrlf_empty" => ok(), ok();
    co6_long_line_2047: "co6_long_line_2047" => ok(), ok();
    co6_long_line_2047_worktree: "co6_long_line_2047_worktree" => ok(), ok();
    co6_astextplain: "co6_astextplain" => ok(), ok();
    // Conversions: files as git wrote them, and local changes of them.
    co6_written_target_changes: "co6_written_target_changes" => ok(), ok();
    co6_written_racy_target_changes: "co6_written_racy_target_changes" => ok(), ok();
    // Intended difference: `git read-tree` refuses a file with other metadata than the index
    // records. `git switch` compares its content first, as gitperoxide does.
    co6_written_as_lf: "co6_written_as_lf" => Differ(refusal(NotUpToDate, "a"), Seen::Ok), ok();
    co6_written_as_lf_unchanged: "co6_written_as_lf_unchanged" => ok(), ok();
    co6_mixed_rewritten: "co6_mixed_rewritten" => both_refuse(NotUpToDate, "a"), ok();
    co6_safecrlf_not_round_trip: "co6_safecrlf_not_round_trip" => ok(), ok();
    // Conversions: entries kept by a checkout that changes the attributes. With Force, git writes
    // the touched `k` again with the same bytes, gitperoxide keeps it (`kept_touched_file_...`).
    co6_kept_touched: "co6_kept_touched" => ok(), ok();
    co6_kept_racy: "co6_kept_racy" => ok(), ok();
    co6_kept_racy_round_trip: "co6_kept_racy_round_trip" => ok(), ok();
    co6_racy_same: "co6_racy_same" => ok(), ok();
    co6_racy_edited: "co6_racy_edited" => ok(), ok();
    // Intended differences: a touched file that converts to its blob but has other bytes than git
    // writes for it. Safe writes the target's file over it, as `git switch` does, and Force
    // refuses it where the target keeps it, as it would be written again.
    co6_ident_rewritten: "co6_ident_rewritten" => Differ(refusal(NotUpToDate, "a"), Seen::Ok), ok();
    co6_ident_rewritten_kept: "co6_ident_rewritten_kept" => ok(), ours_unsupported();
    // Intended difference: a touched file that git wrote with CRLF can be written again as it
    // is, so gitperoxide keeps it with Safe, as for other touched files.
    co6_touched_crlf: "co6_touched_crlf" => Differ(refusal(NotUpToDate, "a"), Seen::Ok), ok();
    // Intended difference: with Force, git writes the touched `k` again with the new conversion.
    co6_touched_conversion_changes: "co6_touched_conversion_changes" =>
        ok(), Differ(Seen::Ok, Unsupported);
    // Conversions that are not supported.
    co6_driver_smudge: "co6_driver_smudge" => ours_unsupported(), ours_unsupported();
    // The driver cannot be started and is not required, so git writes the file unconverted.
    co6_driver_process: "co6_driver_process" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    co6_driver_touched: "co6_driver_touched" => ok(), Differ(Seen::Ok, Unsupported);
    co6_encoding: "co6_encoding" => ours_unsupported(), ours_unsupported();
    co6_encoding_without_value: "co6_encoding_without_value" =>
        git_fails_ours_unsupported(), git_fails_ours_unsupported();
    co6_encoding_unset: "co6_encoding_unset" => ours_unsupported(), ours_unsupported();
    co6_encoding_utf8: "co6_encoding_utf8" => ours_unsupported(), ours_unsupported();
    co6_ident_expanded: "co6_ident_expanded" => ours_unsupported(), ours_unsupported();
    co6_ident_expanded_space: "co6_ident_expanded_space" => ours_unsupported(), ours_unsupported();
    co6_remove_dir_attributes_below: "co6_remove_dir_attributes_below" =>
        ours_unsupported(), ours_unsupported();
    co6_remove_staged_attributes_below: "co6_remove_staged_attributes_below" =>
        ok(), ours_unsupported();
    co6_autocrlf_without_value: "co6_autocrlf_without_value" => ok(), ok();
    co6_autocrlf_upper_input: "co6_autocrlf_upper_input" => ok(), ok();
    co6_safecrlf_without_value: "co6_safecrlf_without_value" => ok(), ok();
    co6_eol_bogus: "co6_eol_bogus" => ok(), ok();
    co6_eol_without_value: "co6_eol_without_value" => ok(), ok();
    co6_long_line_2048: "co6_long_line_2048" => ours_unsupported(), ours_unsupported();
    co6_long_line_2048_crlf: "co6_long_line_2048_crlf" => ours_unsupported(), ours_unsupported();
    co6_long_line_2048_worktree: "co6_long_line_2048_worktree" =>
        ours_unsupported(), ours_unsupported();
    co6_long_line_2048_crlf_worktree: "co6_long_line_2048_crlf_worktree" =>
        ours_unsupported(), ours_unsupported();
    co6_attributes_nul: "co6_attributes_nul" => ours_unsupported(), ours_unsupported();
    co6_attributes_bom: "co6_attributes_bom" => ours_unsupported(), ours_unsupported();
    co6_index_attributes_bom: "co6_index_attributes_bom" => ours_unsupported(), ours_unsupported();
    co6_worktree_attributes_long_line: "co6_worktree_attributes_long_line" =>
        ours_unsupported(), ours_unsupported();
    co6_attr_tree: "co6_attr_tree" => ours_unsupported(), ours_unsupported();
    co6_attributes_file: "co6_attributes_file" => ok(), ok();
    co6_attributes_file_macro_definition: "co6_attributes_file_macro_definition" => ok(), ok();
    co6_attributes_file_macro_use: "co6_attributes_file_macro_use" => ok(), ok();
    co6_attributes_file_astextplain: "co6_attributes_file_astextplain" => ok(), ok();
    co6_attributes_file_relative: "co6_attributes_file_relative" => ok(), ok();
    co6_attributes_file_empty: "co6_attributes_file_empty" => ok(), ok();
    co6_attributes_file_optional: "co6_attributes_file_optional" => ok(), ok();
    co6_attributes_file_prefix: "co6_attributes_file_prefix" =>
        ours_unsupported(), ours_unsupported();
    co6_attributes_file_bom: "co6_attributes_file_bom" => ok(), ok();
    co6_attributes_file_nul: "co6_attributes_file_nul" => ours_unsupported(), ours_unsupported();
    co6_attributes_file_long_line: "co6_attributes_file_long_line" =>
        ours_unsupported(), ours_unsupported();
    co6_attributes_file_quoted_macro: "co6_attributes_file_quoted_macro" =>
        ours_unsupported(), ours_unsupported();
    co6_attributes_file_overridden: "co6_attributes_file_overridden" => ok(), ok();
    co6_attributes_file_macro_again: "co6_attributes_file_macro_again" => ok(), ok();
    co6_attributes_file_unchanged: "co6_attributes_file_unchanged" => ok(), ok();
    co6_attributes_file_modified: "co6_attributes_file_modified" =>
        both_refuse(NotUpToDate, "a"), ok();
    co6_attributes_file_ident: "co6_attributes_file_ident" => ok(), ok();
    co6_attributes_file_filter_undefined: "co6_attributes_file_filter_undefined" => ok(), ok();
    co6_attributes_file_filter: "co6_attributes_file_filter" =>
        ours_unsupported(), ours_unsupported();
    co6_attributes_file_encoding: "co6_attributes_file_encoding" =>
        ours_unsupported(), ours_unsupported();
    co6_attributes_file_tracked: "co6_attributes_file_tracked" => ok(), ok();
    co6_attributes_file_added: "co6_attributes_file_added" => ok(), ok();
    co6_attributes_file_removed: "co6_attributes_file_removed" =>
        ours_unsupported(), ours_unsupported();
    co6_attributes_file_removed_alone: "co6_attributes_file_removed_alone" => ok(), ok();
    co6_attributes_file_changed: "co6_attributes_file_changed" =>
        ours_unsupported(), ours_unsupported();
    co6_attributes_file_touched: "co6_attributes_file_touched" => ok(), ours_unsupported();
    // 1. Worktree-only modification.
    row_1a: "1a" => ok(), ok();
    row_1b: "1b" => both_refuse(NotUpToDate, "f"), ok();
    row_1c: "1c" => both_refuse(NotUpToDate, "f"), ok();
    row_1d: "1d" => both_refuse(NotUpToDate, "f"), ok();
    // 2. Worktree deletion.
    row_2a: "2a" => ok(), ok();
    row_2b: "2b" => ok(), ok();
    row_2c: "2c" => ok(), ok();
    // 3. Staged changes, with the worktree as the index.
    row_3a: "3a" => ok(), ok();
    row_3b: "3b" => ok(), ok();
    row_3c: "3c" => both_refuse(WouldOverwrite, "f"), ok();
    row_3d: "3d" => ok(), ok();
    row_3e: "3e" => both_refuse(WouldOverwrite, "f"), ok();
    row_3f: "3f" => ok(), ok();
    row_3g: "3g" => ok(), ok();
    row_3h: "3h" => ok(), ok();
    row_3i: "3i" => both_refuse(WouldOverwrite, "f"), ok();
    row_3j: "3j" => ok(), ok();
    row_3k: "3k" => both_refuse(WouldOverwrite, "f"), ok();
    row_3l: "3l" => both_refuse(UntrackedWouldBeRemoved, "f"), ok();
    // 4. Staged changes and a further change in the worktree.
    row_4a: "4a" => ok(), ok();
    row_4b: "4b" => ok(), ok();
    row_4c: "4c" => both_refuse(WouldOverwrite, "f"), ok();
    row_4d: "4d" => ok(), ok();
    row_4e: "4e" => ok(), ok();
    row_4f: "4f" => ok(), ok();
    row_4g: "4g" => ok(), ok();
    row_4h: "4h" => ok(), ok();
    row_4i: "4i" => both_refuse(WouldOverwrite, "f"), ok();
    row_4j: "4j" => ok(), ok();
    row_4k: "4k" => both_refuse(WouldOverwrite, "f"), ok();
    row_4l: "4l" => both_refuse(WouldOverwrite, "f"), ok();
    // 5. Intent-to-add.
    row_5a: "5a" => ok(), ok();
    row_5b: "5b" => both_refuse(WouldOverwrite, "f"), ok();
    row_5c: "5c" => both_refuse(WouldOverwrite, "f"), ok();
    // 6. Stat-only and racy changes.
    row_6a: "6a" => both_refuse(NotUpToDate, "f"), ok();
    // The edit shows only in the status change time, which Git for Windows does not use to
    // detect it: there, git and gitperoxide both take it for an unchanged file and overwrite it.
    row_6b: "6b" =>
        if cfg!(windows) { ok() } else { both_refuse(NotUpToDate, "f") }, ok();
    row_6c: "6c" => ok(), ok();
    row_6d: "6d" => ok(), ok();
    row_6e: "6e" => ok(), ok();
    row_6f: "6f" => both_refuse(NotUpToDate, "f"), ok();
    row_6g: "6g" => both_refuse(NotUpToDate, "f"), ok();
    row_6h: "6h" => ok(), ok();
    // Intended difference: git refuses a file that was only touched, as it compares the file
    // metadata only; gitperoxide compares the content.
    row_6s1: "6s1" => Differ(refusal(NotUpToDate, "f"), Seen::Ok), ok();
    row_6s2: "6s2" => ok(), ok();
    // Intended difference: as 6s1.
    row_6s3: "6s3" => Differ(refusal(NotUpToDate, "f"), Seen::Ok), ok();
    row_6s4: "6s4" => ok(), ok();
    row_6s5: "6s5" => ok(), ok();
    // 7. Untracked and ignored files in the way.
    row_7a: "7a" => both_refuse(UntrackedWouldBeOverwritten, "n"), ok();
    row_7b: "7b" => both_refuse(UntrackedWouldBeOverwritten, "n"), ok();
    // Intended difference: git overwrites an ignored file; gitperoxide refuses as for
    // untracked files.
    row_7c: "7c" => Differ(Seen::Ok, refusal(UntrackedWouldBeOverwritten, "n")), ok();
    // A directory at a new file's path: Safe refuses to lose the file in it, Force removes it.
    row_7d: "7d" => both_refuse(WouldLoseUntrackedFiles, "n"), ok();
    row_7e: "7e" => ok(), ok();
    row_7f: "7f" => ok(), ok();
    row_7g: "7g" => ok(), ok();
    row_7h: "7h" => both_refuse(UntrackedWouldBeOverwritten, "n"), ok();
    // Intended difference: as 7d, for an ignored file in the directory, which git removes in
    // both modes; gitperoxide refuses it with Safe as for untracked files.
    row_7i: "7i" => Differ(Seen::Ok, refusal(WouldLoseUntrackedFiles, "n")), ok();
    row_7j: "7j" => ok(), ok();
    // 8. Unmerged paths.
    row_8a: "8a" => Both(Seen::Unmerged), ok();
    row_8b: "8b" => Both(Seen::Unmerged), ok();
    row_8c: "8c" => Both(Seen::Unmerged), ok();
    row_8d: "8d" => Both(Seen::Unmerged), ok();
    // 9. assume-unchanged.
    row_9a: "9a" => ok(), ok();
    row_9b: "9b" => both_refuse(NotUpToDate, "f"), both_refuse(NotUpToDate, "f");
    row_9c: "9c" => both_refuse(NotUpToDate, "f"), both_refuse(NotUpToDate, "f");
    // 10. Several offending paths: git reports the first, gitperoxide all of them.
    row_10a: "10a" => both_refuse(NotUpToDate, "a1"), ok();
    row_10b: "10b" => both_refuse(WouldOverwrite, "m"), ok();
    row_10c: "10c" => both_refuse(NotUpToDate, "p"), ok();
    row_10d: "10d" => both_refuse(UntrackedWouldBeOverwritten, "p"), ok();
    row_10e: "10e" => both_refuse(WouldOverwrite, "p"), ok();
    row_10f: "10f" => both_refuse(UntrackedWouldBeOverwritten, "a"), ok();
    row_10g: "10g" => both_refuse(NotUpToDate, "a"), ok();
    row_10h: "10h" => both_refuse(WouldOverwrite, "a"), ok();
    // 11. Paths only the index has.
    row_11a: "11a" => ok(), ok();
    row_11b: "11b" => ok(), ok();
    row_11c: "11c" => ok(), ok();
    // 12. The file metadata of kept entries.
    row_12a: "12a" => ok(), ok();

    // Intended differences: with Safe, git drops a staged file where the target has a
    // directory of the same name, and staged files below a directory where the target has a
    // file; gitperoxide refuses to lose them. Force discards them, as git does.
    // With Safe, git refuses it instead where `core.ignorecase` is false.
    staged_file_target_dir: "staged_file_target_dir" =>
        if filesystem_ignores_case() {
            Differ(Seen::Ok, refusal(WouldOverwrite, "s"))
        } else {
            Differ(refusal(UntrackedWouldBeOverwritten, "s"), refusal(WouldOverwrite, "s"))
        },
        ok();
    staged_dir_target_file: "staged_dir_target_file" =>
        Differ(Seen::Ok, refusal(WouldOverwrite, "s/x")), ok();
    staged_dir_target_file_untracked: "staged_dir_target_file_untracked" =>
        Differ(refusal(WouldLoseUntrackedFiles, "s"), refusal(WouldOverwrite, "s/x")), ok();
    // The index already has a staged change between a file and a directory, which the target
    // does not touch: Safe keeps it, Force goes back to the target.
    staged_dir_head_file: "staged_dir_head_file" => ok(), ok();

    // Intended differences: git takes an intent-to-add entry as equal to the empty blob of a
    // tree; gitperoxide does not support that case.
    intent_to_add_empty_target: "intent_to_add_empty_target" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    intent_to_add_empty_target_head_file: "intent_to_add_empty_target_head_file" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    intent_to_add_empty_head_target_changes: "intent_to_add_empty_head_target_changes" =>
        Differ(refusal(NotUpToDate, "e"), Unsupported), Differ(Seen::Ok, Unsupported);
    intent_to_add_empty_head_target_removes: "intent_to_add_empty_head_target_removes" =>
        Differ(refusal(NotUpToDate, "e"), Unsupported), Differ(Seen::Ok, Unsupported);
    intent_to_add_empty_head_and_target: "intent_to_add_empty_head_and_target" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    intent_to_add_empty_head_and_target_other_change:
        "intent_to_add_empty_head_and_target_other_change" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);

    // Intended difference: an ignored file at a path whose deletion is staged is refused like
    // an untracked one; git leaves it.
    ignored_3l: "ignored_3l" => Differ(Seen::Ok, refusal(UntrackedWouldBeRemoved, "g")), ok();

    // The mark is kept where the entry does not change, and dropped where it does.
    assume_unchanged_target_changes_other: "assume_unchanged_target_changes_other" => ok(), ok();
    assume_unchanged_modified_target_same: "assume_unchanged_modified_target_same" => ok(), ok();
    // Intended difference: git refuses a touched assume-unchanged file in both modes, as it
    // compares the file metadata only; gitperoxide compares the content.
    assume_unchanged_touched: "assume_unchanged_touched" =>
        Differ(refusal(NotUpToDate, "g"), Seen::Ok), Differ(refusal(NotUpToDate, "g"), Seen::Ok);

    // `n.txt` sorts before `n/y`, so it comes first although `n` is the reported path of `n/y`.
    order: "order" => both_refuse(UntrackedWouldBeOverwritten, "n.txt"), ok();

    // Intended differences: tracked paths blocked by a file at a parent are not supported; git
    // refuses them with Safe and handles them with Force.
    file_at_parent_target_changes: "file_at_parent_target_changes" =>
        Differ(refusal(NotUpToDate, "d/f"), Unsupported), Differ(Seen::Ok, Unsupported);
    file_at_parent_target_removes: "file_at_parent_target_removes" =>
        Differ(refusal(NotUpToDate, "d/f"), Unsupported), Differ(Seen::Ok, Unsupported);
    // A directory at a tracked file's path. Force replaces it with the target's file, or leaves
    // it where the target removes the path, reporting the path as not removed.
    dir_at_file_target_changes: "dir_at_file_target_changes" =>
        both_refuse(NotUpToDate, "g"), ok();
    dir_at_file_target_removes: "dir_at_file_target_removes" =>
        both_refuse(WouldLoseUntrackedFiles, "g"), ok();
    dir_at_file_target_same: "dir_at_file_target_same" => ok(), ok();
    unmerged_dir_target_changes: "unmerged_dir_target_changes" =>
        Both(Seen::Unmerged), Differ(Seen::Ok, Unsupported);
    unmerged_dir_target_removes: "unmerged_dir_target_removes" =>
        Both(Seen::Unmerged), Differ(Seen::Ok, Unsupported);

    // Intended differences: tracked paths behind a symbolic link to a directory outside the
    // worktree are not supported. git refuses some of them with Safe and handles them with
    // Force, without changing the directory outside.
    #[cfg(unix)]
    symlink_parent_target_same: "symlink_parent_target_same" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    #[cfg(unix)]
    symlink_parent_target_changes: "symlink_parent_target_changes" =>
        Differ(refusal(NotUpToDate, "d/f"), Unsupported), Differ(Seen::Ok, Unsupported);
    #[cfg(unix)]
    symlink_parent_target_removes: "symlink_parent_target_removes" =>
        Differ(refusal(NotUpToDate, "d/f"), Unsupported), Differ(Seen::Ok, Unsupported);
    #[cfg(unix)]
    staged_deletion_symlink_parent_target_removes:
        "staged_deletion_symlink_parent_target_removes" =>
        Differ(refusal(UntrackedWouldBeRemoved, "d"), Unsupported), Differ(Seen::Ok, Unsupported);
    #[cfg(unix)]
    staged_deletion_symlink_parent_target_same: "staged_deletion_symlink_parent_target_same" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    #[cfg(unix)]
    staged_deletion_symlink_parent_target_changes:
        "staged_deletion_symlink_parent_target_changes" =>
        Differ(refusal(WouldOverwrite, "d/f"), Unsupported), Differ(Seen::Ok, Unsupported);
    #[cfg(unix)]
    unmerged_symlink_parent_target_changes: "unmerged_symlink_parent_target_changes" =>
        Both(Seen::Unmerged), Differ(Seen::Ok, Unsupported);
    #[cfg(unix)]
    unmerged_symlink_parent_target_removes: "unmerged_symlink_parent_target_removes" =>
        Both(Seen::Unmerged), Differ(Seen::Ok, Unsupported);

    // assume-unchanged entries are smudged like others, as git does.
    assume_unchanged_racily_changed: "6h_assume_unchanged" => ok(), ok();
    // Force removes the file once and writes both paths.
    untracked_file_at_parent_of_two_paths: "7h_two_paths" =>
        both_refuse(UntrackedWouldBeOverwritten, "n"), ok();
    // A symbolic link at a tracked file's path is a modification. Force replaces the link
    // itself; the directory it points to is unchanged.
    #[cfg(unix)]
    symlink_at_tracked_path_target_same: "symlink_at_tracked_path_target_same" => ok(), ok();
    #[cfg(unix)]
    symlink_at_tracked_path_target_changes: "symlink_at_tracked_path_target_changes" =>
        both_refuse(NotUpToDate, "f"), ok();
    // Intended difference: with Force, an untracked symbolic link to a directory at the parent
    // of a new path is not supported, since gix would read the new path's attributes through
    // it; git removes the link itself, and the directory it points to is unchanged.
    #[cfg(unix)]
    symlink_at_new_parent: "symlink_at_new_parent" =>
        both_refuse(UntrackedWouldBeOverwritten, "n"), Differ(Seen::Ok, Unsupported);
    #[cfg(unix)]
    symlink_at_new_parent_with_file_outside: "symlink_at_new_parent_with_file_outside" =>
        both_refuse(UntrackedWouldBeOverwritten, "n"), Differ(Seen::Ok, Unsupported);

    // Executable files and symbolic links with `core.fileMode` and `core.symlinks` false.
    filemode_off_new_executable: "filemode_off_new_executable" => ok(), ok();
    filemode_off_executable_bit_added: "filemode_off_executable_bit_added" => ok(), ok();
    filemode_off_executable_bit_in_worktree: "filemode_off_executable_bit_in_worktree" =>
        ok(), ok();
    filemode_off_kept_entry_keeps_its_mode: "filemode_off_kept_entry_keeps_its_mode" =>
        ok(), ok();
    symlinks_off_new_link: "symlinks_off_new_link" => ok(), ok();
    symlinks_off_target_changes: "symlinks_off_target_changes" => ok(), ok();
    symlinks_off_target_changes_modified: "symlinks_off_target_changes_modified" => both_refuse(NotUpToDate, "l"), ok();
    symlinks_off_link_removed: "symlinks_off_link_removed" => ok(), ok();
    symlinks_off_converted: "symlinks_off_converted" => Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    symlinks_off_converted_kept: "symlinks_off_converted_kept" => Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);

    #[cfg(unix)]
    new_executable_and_regular_files: "new_executable_and_regular_files" => ok(), ok();
    #[cfg(unix)]
    executable_bit_added: "executable_bit_added" => ok(), ok();
    #[cfg(unix)]
    executable_bit_added_modified: "executable_bit_added_modified" => both_refuse(NotUpToDate, "f"), ok();
    #[cfg(unix)]
    executable_bit_added_in_worktree: "executable_bit_added_in_worktree" => both_refuse(NotUpToDate, "f"), ok();
    #[cfg(unix)]
    executable_bit_removed: "executable_bit_removed" => ok(), ok();
    #[cfg(unix)]
    executable_bit_removed_in_worktree: "executable_bit_removed_in_worktree" => both_refuse(NotUpToDate, "f"), ok();
    #[cfg(unix)]
    executable_bit_removed_content_changes: "executable_bit_removed_content_changes" =>
        ok(), ok();
    #[cfg(unix)]
    executable_bit_removed_content_changes_in_worktree:
        "executable_bit_removed_content_changes_in_worktree" =>
        both_refuse(NotUpToDate, "f"), ok();
    #[cfg(unix)]
    file_to_link_content_changes: "file_to_link_content_changes" => ok(), ok();
    #[cfg(unix)]
    file_to_link_content_changes_modified: "file_to_link_content_changes_modified" =>
        both_refuse(NotUpToDate, "f"), ok();
    #[cfg(unix)]
    executable_bit_added_head_same: "executable_bit_added_head_same" => ok(), ok();
    #[cfg(unix)]
    executable_bit_removed_head_same: "executable_bit_removed_head_same" => ok(), ok();
    #[cfg(unix)]
    executable_bits_of_others: "executable_bits_of_others" => ok(), ok();
    #[cfg(unix)]
    executable_bits_of_others_racy: "executable_bits_of_others_racy" => ok(), ok();
    #[cfg(unix)]
    co6_attributes_file_link_added: "co6_attributes_file_link_added" =>
        ours_unsupported(), ours_unsupported();
    #[cfg(unix)]
    co6_attributes_file_below_link_added: "co6_attributes_file_below_link_added" =>
        ours_unsupported(), ours_unsupported();
    #[cfg(unix)]
    executable_bit_added_hard_link: "executable_bit_added_hard_link" => ok(), ok();
    #[cfg(unix)]
    link_added: "link_added" => ok(), ok();
    #[cfg(unix)]
    link_target_changes: "link_target_changes" => ok(), ok();
    #[cfg(unix)]
    link_target_changes_modified: "link_target_changes_modified" => both_refuse(NotUpToDate, "l"), ok();
    #[cfg(unix)]
    link_target_changes_in_worktree: "link_target_changes_in_worktree" => both_refuse(NotUpToDate, "l"), ok();
    #[cfg(unix)]
    link_to_file: "link_to_file" => ok(), ok();
    #[cfg(unix)]
    link_to_file_replaced_by_file: "link_to_file_replaced_by_file" => both_refuse(NotUpToDate, "l"), ok();
    #[cfg(unix)]
    file_to_link: "file_to_link" => ok(), ok();
    #[cfg(unix)]
    file_to_link_replaced_by_link: "file_to_link_replaced_by_link" => both_refuse(NotUpToDate, "f"), ok();
    #[cfg(unix)]
    link_removed: "link_removed" => ok(), ok();
    #[cfg(unix)]
    link_removed_replaced_by_file: "link_removed_replaced_by_file" => both_refuse(NotUpToDate, "l"), ok();
    #[cfg(unix)]
    link_head_same_retargeted: "link_head_same_retargeted" => ok(), ok();
    #[cfg(unix)]
    link_head_same_replaced_by_file: "link_head_same_replaced_by_file" => ok(), ok();
    #[cfg(unix)]
    untracked_link_at_new_link: "untracked_link_at_new_link" => both_refuse(UntrackedWouldBeOverwritten, "n"), ok();
    #[cfg(unix)]
    untracked_link_at_new_file: "untracked_link_at_new_file" => both_refuse(UntrackedWouldBeOverwritten, "n"), ok();
    #[cfg(unix)]
    link_outside_removed: "link_outside_removed" => ok(), ok();
    #[cfg(unix)]
    link_outside_to_file: "link_outside_to_file" => ok(), ok();
    #[cfg(unix)]
    link_outside_target_changes: "link_outside_target_changes" => ok(), ok();
    #[cfg(unix)]
    link_to_outside_file_removed: "link_to_outside_file_removed" => ok(), ok();
    #[cfg(unix)]
    link_to_outside_file_to_file: "link_to_outside_file_to_file" => ok(), ok();
    #[cfg(unix)]
    link_to_outside_file_target_changes: "link_to_outside_file_target_changes" => ok(), ok();
    #[cfg(unix)]
    staged_deletion_link_target_removes: "staged_deletion_link_target_removes" => both_refuse(UntrackedWouldBeRemoved, "s"), ok();
    #[cfg(unix)]
    staged_deletion_link_target_same: "staged_deletion_link_target_same" => ok(), ok();
    #[cfg(unix)]
    staged_deletion_link_target_changes: "staged_deletion_link_target_changes" => both_refuse(WouldOverwrite, "s"), ok();
    #[cfg(unix)]
    unmerged_link_target_changes: "unmerged_link_target_changes" => Both(Seen::Unmerged), ok();
    #[cfg(unix)]
    unmerged_link_target_removes: "unmerged_link_target_removes" => Both(Seen::Unmerged), ok();
    // Intended difference: where the filesystem ignores case, a symbolic link renamed to
    // another case is not taken for the removed link, unlike a regular file, and Safe refuses
    // it as in the way; git renames it.
    #[cfg(unix)]
    link_renamed_in_case: "link_renamed_in_case" =>
        if filesystem_ignores_case() {
            Differ(Seen::Ok, refusal(UntrackedWouldBeOverwritten, "l"))
        } else {
            ok()
        },
        ok();
    #[cfg(unix)]
    symlinks_off_real_link: "symlinks_off_real_link" => ok(), ok();
    #[cfg(unix)]
    symlinks_off_real_link_head_same: "symlinks_off_real_link_head_same" => ok(), ok();
    #[cfg(unix)]
    symlinks_off_real_link_modified: "symlinks_off_real_link_modified" => both_refuse(NotUpToDate, "l"), ok();

    // Changes between files and directories, between HEAD and the target.
    df_file_to_dir: "df_file_to_dir" => ok(), ok();
    df_file_to_dir_modified: "df_file_to_dir_modified" => both_refuse(NotUpToDate, "a"), ok();
    df_file_to_dir_missing: "df_file_to_dir_missing" => ok(), ok();
    // Intended difference: a tracked file that is a directory in the worktree, where the target
    // adds a path below it, is not supported. git refuses it with Safe; with Force, it leaves
    // the directory and overwrites the files in it that the target has.
    df_file_to_dir_already_dir: "df_file_to_dir_already_dir" =>
        Differ(refusal(WouldLoseUntrackedFiles, "a"), Unsupported), Differ(Seen::Ok, Unsupported);
    df_file_to_deep_dir: "df_file_to_deep_dir" => ok(), ok();
    // The directory becomes empty once its files are removed, and is removed with them.
    df_dir_to_file: "df_dir_to_file" => ok(), ok();
    df_nested_dir_to_file: "df_nested_dir_to_file" => ok(), ok();
    df_dir_to_file_in_dir: "df_dir_to_file_in_dir" => ok(), ok();
    df_nested_dir_to_file_in_dir: "df_nested_dir_to_file_in_dir" => ok(), ok();
    df_dir_to_file_modified: "df_dir_to_file_modified" => both_refuse(NotUpToDate, "d/x"), ok();
    df_dir_to_file_untracked: "df_dir_to_file_untracked" =>
        both_refuse(WouldLoseUntrackedFiles, "d"), ok();
    df_dir_to_file_untracked_nested: "df_dir_to_file_untracked_nested" =>
        both_refuse(WouldLoseUntrackedFiles, "d"), ok();
    // Intended differences: git removes ignored files in the directory with Safe; gitperoxide
    // refuses as for untracked files.
    df_dir_to_file_ignored: "df_dir_to_file_ignored" =>
        Differ(Seen::Ok, refusal(WouldLoseUntrackedFiles, "d")), ok();
    df_dir_to_file_ignored_directory: "df_dir_to_file_ignored_directory" =>
        Differ(Seen::Ok, refusal(WouldLoseUntrackedFiles, "d")), ok();
    df_dir_to_file_ignored_and_untracked: "df_dir_to_file_ignored_and_untracked" =>
        both_refuse(WouldLoseUntrackedFiles, "d"), ok();
    df_dir_to_file_empty_dir: "df_dir_to_file_empty_dir" => ok(), ok();
    df_dir_to_file_missing: "df_dir_to_file_missing" => ok(), ok();
    df_dir_to_file_missing_dir: "df_dir_to_file_missing_dir" => ok(), ok();
    // Intended difference: a file at the directory of tracked files is not supported; git
    // refuses it with Safe and replaces it with Force.
    df_dir_to_file_file: "df_dir_to_file_file" =>
        Differ(refusal(UntrackedWouldBeOverwritten, "d"), Unsupported),
        Differ(Seen::Ok, Unsupported);
    // Intended difference: with Force, git removes a repository in the directory, with its
    // history; gitperoxide does not support it.
    df_dir_to_file_nested_repo: "df_dir_to_file_nested_repo" =>
        both_refuse(WouldLoseUntrackedFiles, "d"), Differ(Seen::Ok, Unsupported);

    // With the index.
    df_staged_change_file_to_dir: "df_staged_change_file_to_dir" =>
        both_refuse(WouldOverwrite, "a"), ok();
    df_staged_deletion_file_to_dir: "df_staged_deletion_file_to_dir" =>
        both_refuse(UntrackedWouldBeRemoved, "a"), ok();
    // Intended differences: with Safe, git drops staged changes and additions below the
    // directory, with their files.
    df_staged_change_dir_to_file: "df_staged_change_dir_to_file" =>
        Differ(Seen::Ok, refusal(WouldOverwrite, "d/x")), ok();
    df_staged_addition_dir_to_file: "df_staged_addition_dir_to_file" =>
        Differ(Seen::Ok, refusal(WouldOverwrite, "d/y")), ok();
    df_intent_to_add_dir_to_file: "df_intent_to_add_dir_to_file" =>
        both_refuse(NotUpToDate, "d/y"), ok();
    df_staged_deletion_dir_to_file: "df_staged_deletion_dir_to_file" =>
        both_refuse(WouldLoseUntrackedFiles, "d"), ok();
    df_index_has_the_target_dir: "df_index_has_the_target_dir" => ok(), ok();
    df_staged_file_head_dir: "df_staged_file_head_dir" => ok(), ok();

    // A directory at a new file's path.
    df_new_file_dir_ignored_and_untracked: "df_new_file_dir_ignored_and_untracked" =>
        both_refuse(WouldLoseUntrackedFiles, "n"), ok();
    // Intended difference: as `df_dir_to_file_ignored`.
    df_new_file_dir_ignored_deep: "df_new_file_dir_ignored_deep" =>
        Differ(Seen::Ok, refusal(WouldLoseUntrackedFiles, "n")), ok();
    df_new_file_dir_empty: "df_new_file_dir_empty" => ok(), ok();
    // Intended difference: as `df_dir_to_file_nested_repo`.
    df_new_file_dir_nested_repo: "df_new_file_dir_nested_repo" =>
        both_refuse(WouldLoseUntrackedFiles, "n"), Differ(Seen::Ok, Unsupported);

    // A directory at a tracked file's path that the target removes: Force leaves it. Git for
    // Windows removes it when it is empty; gitperoxide leaves it there as well, and reports the
    // path as not removed.
    df_tracked_dir_target_removes_empty: "df_tracked_dir_target_removes_empty" =>
        both_refuse(NotUpToDate, "g"),
        if cfg!(windows) { Differ(Seen::Ok, Seen::Ok) } else { ok() };
    // Intended differences in the kind only: git says the path is not up to date.
    df_tracked_dir_target_removes_ignored: "df_tracked_dir_target_removes_ignored" =>
        Differ(refusal(NotUpToDate, "g"), refusal(WouldLoseUntrackedFiles, "g")), ok();
    df_tracked_dir_below_new_file: "df_tracked_dir_below_new_file" =>
        Differ(refusal(NotUpToDate, "d/x"), refusal(WouldLoseUntrackedFiles, "d/x")), ok();

    // A directory at a path whose deletion is staged.
    df_staged_deletion_dir_target_removes: "df_staged_deletion_dir_target_removes" => ok(), ok();
    df_staged_deletion_dir_untracked_target_removes:
        "df_staged_deletion_dir_untracked_target_removes" =>
        both_refuse(WouldLoseUntrackedFiles, "s"), ok();
    df_staged_deletion_dir_untracked_target_same:
        "df_staged_deletion_dir_untracked_target_same" => ok(), ok();
    df_staged_deletion_dir_untracked_target_changes:
        "df_staged_deletion_dir_untracked_target_changes" =>
        both_refuse(WouldOverwrite, "s"), ok();

    // The order of refusals.
    df_order_changed_and_untracked: "df_order_changed_and_untracked" =>
        both_refuse(NotUpToDate, "d/x"), ok();
    df_order_untracked_dot: "df_order_untracked_dot" =>
        both_refuse(WouldLoseUntrackedFiles, "d"), ok();
    df_order_untracked_dash: "df_order_untracked_dash" =>
        both_refuse(WouldLoseUntrackedFiles, "d"), ok();
    df_order_untracked_zero: "df_order_untracked_zero" =>
        both_refuse(WouldLoseUntrackedFiles, "d"), ok();
    df_order_changed_dot: "df_order_changed_dot" => both_refuse(NotUpToDate, "d/x"), ok();
    df_order_new_file_dir_dot: "df_order_new_file_dir_dot" =>
        both_refuse(WouldLoseUntrackedFiles, "n"), ok();
    df_order_file_to_dir_dot: "df_order_file_to_dir_dot" => both_refuse(NotUpToDate, "a"), ok();
    df_order_staged_deletion_file_to_dir_dot: "df_order_staged_deletion_file_to_dir_dot" =>
        both_refuse(UntrackedWouldBeRemoved, "a"), ok();

    // Symbolic links. The directory outside the worktree is unchanged.
    // Intended difference: with Force, a symbolic link at a tracked file where the target has a
    // directory is not supported, as gix would read attributes through it.
    #[cfg(unix)]
    df_file_to_dir_link_outside: "df_file_to_dir_link_outside" =>
        both_refuse(NotUpToDate, "a"), Differ(Seen::Ok, Unsupported);
    #[cfg(unix)]
    df_dir_to_file_untracked_link: "df_dir_to_file_untracked_link" =>
        both_refuse(WouldLoseUntrackedFiles, "d"), ok();
    #[cfg(unix)]
    df_dir_to_file_tracked_link: "df_dir_to_file_tracked_link" => ok(), ok();
    // Intended difference: a symbolic link at the directory of tracked files is not supported.
    #[cfg(unix)]
    df_dir_to_file_link_outside: "df_dir_to_file_link_outside" =>
        Differ(refusal(UntrackedWouldBeOverwritten, "d"), Unsupported),
        Differ(Seen::Ok, Unsupported);
    #[cfg(unix)]
    df_new_file_dir_untracked_link: "df_new_file_dir_untracked_link" =>
        both_refuse(WouldLoseUntrackedFiles, "n"), ok();
    // Intended difference: as `df_dir_to_file_ignored`.
    #[cfg(unix)]
    df_new_file_dir_ignored_link: "df_new_file_dir_ignored_link" =>
        Differ(Seen::Ok, refusal(WouldLoseUntrackedFiles, "n")), ok();

    // A directory that cannot be emptied. With Safe, git refuses as gitperoxide does, except
    // where the directory holds ignored files only: git stops there as with Force.
    #[cfg(unix)]
    df_fail_one: "df_fail_one" => both_refuse(WouldLoseUntrackedFiles, "d"), Expect::Stops;
    #[cfg(unix)]
    df_fail_first_of_two: "df_fail_first_of_two" =>
        both_refuse(WouldLoseUntrackedFiles, "d"), Expect::Stops;
    #[cfg(unix)]
    df_fail_second_of_two: "df_fail_second_of_two" =>
        both_refuse(WouldLoseUntrackedFiles, "d"), Expect::Stops;
    #[cfg(unix)]
    df_fail_ignored: "df_fail_ignored" =>
        Differ(Seen::Failed, refusal(WouldLoseUntrackedFiles, "n")), Expect::Stops;

    // Names that APFS folds together and gitperoxide takes for different ones, as git does
    // whatever `core.ignoreCase` says. Where the filesystem distinguishes case, they are
    // different names for both.
    #[cfg(unix)]
    fold_long_s_to_dir: "fold_long_s_to_dir" =>
        on_folding(both_refuse(UntrackedWouldBeOverwritten, "s")), ok();
    #[cfg(unix)]
    fold_dir_to_long_s: "fold_dir_to_long_s" =>
        on_folding(both_refuse(WouldLoseUntrackedFiles, "\u{17f}")), ok();
    #[cfg(unix)]
    fold_dir_to_long_s_untracked: "fold_dir_to_long_s_untracked" =>
        on_folding(both_refuse(WouldLoseUntrackedFiles, "\u{17f}")), ok();
    #[cfg(unix)]
    fold_new_long_s_over_dir: "fold_new_long_s_over_dir" =>
        on_folding(both_refuse(WouldLoseUntrackedFiles, "\u{17f}")), ok();
    #[cfg(unix)]
    fold_sharp_s_to_dir: "fold_sharp_s_to_dir" =>
        on_folding(both_refuse(UntrackedWouldBeOverwritten, "ss")), ok();
    #[cfg(unix)]
    fold_dir_to_sharp_s_untracked: "fold_dir_to_sharp_s_untracked" =>
        on_folding(both_refuse(WouldLoseUntrackedFiles, "\u{df}")), ok();
    #[cfg(unix)]
    fold_long_s_to_dir_case_off: "fold_long_s_to_dir_case_off" =>
        on_folding(both_refuse(UntrackedWouldBeOverwritten, "s")), ok();
    #[cfg(unix)]
    fold_dir_to_long_s_case_off: "fold_dir_to_long_s_case_off" =>
        on_folding(both_refuse(WouldLoseUntrackedFiles, "\u{17f}")), ok();
    #[cfg(unix)]
    fold_dir_to_long_s_untracked_case_off: "fold_dir_to_long_s_untracked_case_off" =>
        on_folding(both_refuse(WouldLoseUntrackedFiles, "\u{17f}")), ok();
    #[cfg(unix)]
    fold_new_long_s_over_dir_case_off: "fold_new_long_s_over_dir_case_off" =>
        on_folding(both_refuse(WouldLoseUntrackedFiles, "\u{17f}")), ok();
    #[cfg(unix)]
    fold_sharp_s_to_dir_case_off: "fold_sharp_s_to_dir_case_off" =>
        on_folding(both_refuse(UntrackedWouldBeOverwritten, "ss")), ok();
    #[cfg(unix)]
    fold_dir_to_sharp_s_untracked_case_off: "fold_dir_to_sharp_s_untracked_case_off" =>
        on_folding(both_refuse(WouldLoseUntrackedFiles, "\u{df}")), ok();
    // Submodules (gitlinks), as git handles them without `submodule.recurse`: the index entry
    // changes, the directory at its path is created where there is none and removed where it is
    // empty, and nothing in it is read, written or removed. Nested repositories and
    // `.git/modules` are unchanged by gitperoxide in every scenario.
    // The target adds a gitlink.
    add_absent: "add_absent" => ok(), ok();
    add_emptydir: "add_emptydir" => ok(), ok();
    // Intended difference: a new gitlink over a directory with something in it is refused, as
    // git updates the submodule with `submodule.recurse` set where gitperoxide cannot see it, and
    // then refuses a directory without a repository of its own.
    add_plaindir: "add_plaindir" => Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    add_clone_same: "add_clone_same" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    add_clone_other: "add_clone_other" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    add_file: "add_file" => both_refuse(UntrackedWouldBeOverwritten, "sub"), ok();
    // Intended difference: Safe refuses ignored files in the way, as for files.
    add_ignored: "add_ignored" =>
        Differ(Seen::Ok, refusal(UntrackedWouldBeOverwritten, "sub")), ok();
    add_nested_absent: "add_nested_absent" => ok(), ok();
    add_nested_file: "add_nested_file" => both_refuse(UntrackedWouldBeOverwritten, "x"), ok();
    add_two_level: "add_two_level" => ok(), ok();
    // Intended difference where the filesystem ignores case: a directory of another case only
    // is not taken for the submodule's.
    add_other_case: "add_other_case" =>
        on_folding(Differ(Seen::Ok, refusal(UntrackedWouldBeOverwritten, "sub"))),
        on_folding(Differ(Seen::Ok, Unsupported));
    add_emptydir_nested: "add_emptydir_nested" => ok(), ok();
    add_plaindir_deep: "add_plaindir_deep" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    add_clone_same_untr: "add_clone_same_untr" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    add_gitfile: "add_gitfile" => Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    add_gitfile_untr: "add_gitfile_untr" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    add_bare_git: "add_bare_git" => Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    // git updates the submodule: it refuses `rec_add_plain`, and moves the repository of
    // `rec_add_clone` into `.git/modules`.
    rec_add_plain: "rec_add_plain" =>
        Differ(Seen::Failed, Unsupported), Differ(Seen::Failed, Unsupported);
    rec_add_clone: "rec_add_clone" => Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    // The target changes a gitlink: only the index changes.
    chg_clone_old: "chg_clone_old" => ok(), ok();
    chg_clone_new: "chg_clone_new" => ok(), ok();
    chg_clone_third: "chg_clone_third" => ok(), ok();
    chg_clone_dirty: "chg_clone_dirty" => ok(), ok();
    chg_gitfile: "chg_gitfile" => ok(), ok();
    chg_emptydir: "chg_emptydir" => ok(), ok();
    chg_absent: "chg_absent" => ok(), ok();
    chg_plaindir: "chg_plaindir" => ok(), ok();
    // Intended difference: git removes the file and creates the directory.
    chg_file: "chg_file" => Differ(Seen::Ok, refusal(NotUpToDate, "sub")), ok();
    chg_brokenhead: "chg_brokenhead" => ok(), ok();
    // Intended difference: git does not check an assume-unchanged gitlink.
    au_chg_file: "au_chg_file" =>
        Differ(Seen::Ok, refusal(NotUpToDate, "sub")),
        Differ(Seen::Ok, refusal(NotUpToDate, "sub"));
    // The target removes a gitlink: a directory with anything in it stays, and is reported as
    // not removed.
    rm_clone: "rm_clone" => ok(), ok();
    rm_clone_other: "rm_clone_other" => ok(), ok();
    rm_gitfile: "rm_gitfile" => ok(), ok();
    rm_emptydir: "rm_emptydir" => ok(), ok();
    rm_emptydir_nested: "rm_emptydir_nested" => ok(), ok();
    rm_clone_nested: "rm_clone_nested" => ok(), ok();
    rm_absent: "rm_absent" => ok(), ok();
    rm_plaindir: "rm_plaindir" => ok(), ok();
    // Intended difference: git leaves the file.
    rm_file: "rm_file" => Differ(Seen::Ok, refusal(NotUpToDate, "sub")), ok();
    // The target has the gitlink of HEAD.
    same_clone_other: "same_clone_other" => ok(), ok();
    same_absent: "same_absent" => ok(), ok();
    same_file: "same_file" => ok(), ok();
    // Staged gitlinks.
    st_i_eq_m: "st_I_eq_M" => ok(), ok();
    st_i_other: "st_I_other" => both_refuse(WouldOverwrite, "sub"), ok();
    st_hm_i_other: "st_HM_I_other" => ok(), ok();
    st_add_clone: "st_add_clone" => ok(), ok();
    st_add_empty: "st_add_empty" => ok(), ok();
    st_add_m_same: "st_add_M_same" => ok(), ok();
    st_add_m_other: "st_add_M_other" => both_refuse(WouldOverwrite, "sub"), ok();
    st_rmcached_mrm: "st_rmcached_Mrm" => ok(), ok();
    st_rmcached_mrm_empty: "st_rmcached_Mrm_empty" => ok(), ok();
    // Intended difference: writing the gitlink would hide what is in its directory, which is
    // shown as untracked while the deletion is staged.
    st_rmcached_msame: "st_rmcached_Msame" => ok(), Differ(Seen::Ok, Unsupported);
    st_rmcached_msame_empty: "st_rmcached_Msame_empty" => ok(), ok();
    st_rmcached_mchg: "st_rmcached_Mchg" =>
        both_refuse(WouldOverwrite, "sub"), Differ(Seen::Ok, Unsupported);
    st_rmcached_file: "st_rmcached_file" => both_refuse(UntrackedWouldBeRemoved, "sub"), ok();
    st_rmcached_file_msame: "st_rmcached_file_Msame" => ok(), ok();
    st_rmcached_plain_msame: "st_rmcached_plain_Msame" => ok(), Differ(Seen::Ok, Unsupported);
    st_rmcached_plain_mchg: "st_rmcached_plain_Mchg" =>
        both_refuse(WouldOverwrite, "sub"), Differ(Seen::Ok, Unsupported);
    st_g_to_dir_mback: "st_g_to_dir_Mback" => ok(), Differ(Seen::Ok, Unsupported);
    // Intended difference where the filesystem ignores case: `SUB` is taken for the gitlink's
    // directory, which would hide what is in it.
    st_rmcached_case_msame: "st_rmcached_case_Msame" =>
        ok(), on_folding(Differ(Seen::Ok, Unsupported));
    st_rmcached_case_mchg: "st_rmcached_case_Mchg" =>
        both_refuse(WouldOverwrite, "sub"), on_folding(Differ(Seen::Ok, Unsupported));
    t_file2g_case: "t_file2g_case" =>
        on_folding(both_refuse(NotUpToDate, "sub")), on_folding(Differ(Seen::Ok, Unsupported));
    // Between gitlinks and files.
    t_file2g: "t_file2g" => ok(), ok();
    t_file2g_mod: "t_file2g_mod" => both_refuse(NotUpToDate, "sub"), ok();
    t_file2g_dirat: "t_file2g_dirat" =>
        both_refuse(NotUpToDate, "sub"), Differ(Seen::Ok, Unsupported);
    t_file2g_dirat_plain: "t_file2g_dirat_plain" =>
        both_refuse(NotUpToDate, "sub"), Differ(Seen::Ok, Unsupported);
    t_g2file_empty: "t_g2file_empty" => ok(), ok();
    t_g2file_emptysub: "t_g2file_emptysub" => ok(), ok();
    t_g2file_absent: "t_g2file_absent" => ok(), ok();
    // Intended differences: git removes the submodule with its repository, or the directory
    // with what is in it.
    t_g2file_clone: "t_g2file_clone" =>
        Differ(Seen::Ok, refusal(WouldLoseUntrackedFiles, "sub")), Differ(Seen::Ok, Unsupported);
    t_g2file_gitfile: "t_g2file_gitfile" =>
        Differ(Seen::Ok, refusal(WouldLoseUntrackedFiles, "sub")), Differ(Seen::Ok, Unsupported);
    t_g2file_plain: "t_g2file_plain" =>
        Differ(Seen::Ok, refusal(WouldLoseUntrackedFiles, "sub")), ok();
    t_g2file_ign: "t_g2file_ign" =>
        Differ(Seen::Ok, refusal(WouldLoseUntrackedFiles, "sub")), ok();
    // A gitlink in a directory that the target replaces by a file.
    t_dirwithg2file: "t_dirwithg2file" =>
        Differ(Seen::Ok, refusal(WouldLoseUntrackedFiles, "d")), Differ(Seen::Ok, Unsupported);
    t_dirwithg2file_empty: "t_dirwithg2file_empty" => ok(), ok();
    // Between gitlinks and directories.
    t_dir2g: "t_dir2g" => ok(), ok();
    t_dir2g_untr: "t_dir2g_untr" => Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    t_dir2g_mod: "t_dir2g_mod" => both_refuse(NotUpToDate, "sub/x"), ok();
    t_dir2g_nested: "t_dir2g_nested" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    t_g2dir_empty: "t_g2dir_empty" => ok(), ok();
    t_g2dir_absent: "t_g2dir_absent" => ok(), ok();
    // Intended differences: git writes into the submodule's directory.
    t_g2dir_clone: "t_g2dir_clone" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    t_g2dir_clone_collide: "t_g2dir_clone_collide" =>
        Differ(refusal(UntrackedWouldBeOverwritten, "sub/f"), Unsupported),
        Differ(Seen::Ok, Unsupported);
    st_g_m_dir: "st_g_M_dir" => Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    st_g_m_dir_empty: "st_g_M_dir_empty" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    // Intended difference: git drops the target's gitlink and keeps the staged `sub/x`.
    st_dir_m_g: "st_dir_M_g" => Differ(Seen::Ok, refusal(WouldOverwrite, "sub/x")), ok();
    st_g_over_dir: "st_g_over_dir" => ok(), Differ(Seen::Ok, Unsupported);
    st_del_new_g: "st_del_new_g" =>
        both_refuse(UntrackedWouldBeRemoved, "sub/x"), Differ(Seen::Ok, Unsupported);
    st_del_new_g_empty: "st_del_new_g_empty" => ok(), ok();
    g_renamed_in_case: "g_renamed_in_case" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    // `submodule.recurse`: git updates the submodule, or treats it as without the setting.
    rec_chg: "rec_chg" => Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    rec_rm: "rec_rm" => Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    rec_nogm_chg: "rec_nogm_chg" => Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
    rec_false_chg: "rec_false_chg" => ok(), ok();
    // Symbolic links at gitlink paths.
    #[cfg(unix)]
    add_symlink: "add_symlink" => both_refuse(UntrackedWouldBeOverwritten, "sub"), ok();
    // Intended differences: git removes the link and creates the directory, or leaves it.
    #[cfg(unix)]
    chg_symlink: "chg_symlink" => Differ(Seen::Ok, refusal(NotUpToDate, "sub")), ok();
    #[cfg(unix)]
    rm_symlink: "rm_symlink" => Differ(Seen::Ok, refusal(NotUpToDate, "sub")), ok();
    #[cfg(unix)]
    t_sym2g: "t_sym2g" => ok(), ok();
    // Intended difference: git removes the link itself and writes the file.
    #[cfg(unix)]
    g_to_file_link: "g_to_file_link" => Differ(Seen::Ok, refusal(NotUpToDate, "sub")), ok();
    #[cfg(unix)]
    t_g2sym_clone: "t_g2sym_clone" =>
        Differ(Seen::Ok, refusal(WouldLoseUntrackedFiles, "sub")), Differ(Seen::Ok, Unsupported);
    #[cfg(unix)]
    t_g2sym_empty: "t_g2sym_empty" => ok(), ok();
    // Intended difference: a symbolic link at the parent of a gitlink to remove is not supported.
    #[cfg(unix)]
    g_rm_link_dir_parent: "g_rm_link_dir_parent" =>
        Differ(Seen::Ok, Unsupported), Differ(Seen::Ok, Unsupported);
}

/// gitperoxide reports every path that would lose a local change, in the order git checks them,
/// with the path in the way where that is a parent of the path of the target.
#[test]
fn all_local_changes_are_reported_in_order() {
    let all = |id: &str| -> Vec<(Refusal, String)> {
        let repo = local_changes::scenario(id).build(Format::Sha1);
        match Gitperoxide.checkout_tree(&repo.path, &repo.target_commit, Mode::Safe) {
            CheckoutResult::LocalChanges(changes) => changes,
            other => panic!("{id}: unexpected result {other:?}"),
        }
    };
    let changes = |list: &[(Refusal, &str)]| -> Vec<(Refusal, String)> {
        list.iter()
            .map(|(refusal, path)| (*refusal, (*path).to_owned()))
            .collect()
    };
    assert_eq!(
        all("10a"),
        changes(&[
            (NotUpToDate, "a1"),
            (NotUpToDate, "a2"),
            (WouldOverwrite, "b1"),
            (WouldOverwrite, "b2"),
            (UntrackedWouldBeOverwritten, "c1"),
            (UntrackedWouldBeOverwritten, "c2"),
        ])
    );
    assert_eq!(
        all("order"),
        changes(&[
            (UntrackedWouldBeOverwritten, "n.txt"),
            (UntrackedWouldBeOverwritten, "n"),
        ])
    );
    // A name that is a file on one side and a directory on the other comes with the paths
    // below it, at its place, after them.
    assert_eq!(
        all("df_order_changed_and_untracked"),
        changes(&[(NotUpToDate, "d/x"), (WouldLoseUntrackedFiles, "d")])
    );
    assert_eq!(
        all("df_order_untracked_dot"),
        changes(&[(WouldLoseUntrackedFiles, "d"), (NotUpToDate, "d.txt")])
    );
    assert_eq!(
        all("df_order_untracked_dash"),
        changes(&[(WouldLoseUntrackedFiles, "d"), (NotUpToDate, "d-x")])
    );
    assert_eq!(
        all("df_order_changed_dot"),
        changes(&[(NotUpToDate, "d/x"), (NotUpToDate, "d.txt")])
    );
    assert_eq!(
        all("df_order_new_file_dir_dot"),
        changes(&[(WouldLoseUntrackedFiles, "n"), (NotUpToDate, "n.txt")])
    );
    assert_eq!(
        all("df_order_staged_deletion_file_to_dir_dot"),
        changes(&[
            (UntrackedWouldBeRemoved, "a"),
            (UntrackedWouldBeOverwritten, "a"),
            (NotUpToDate, "a.txt"),
        ])
    );
    // A file of the index in the way of a new path is reported for its own change only.
    assert_eq!(
        all("df_file_to_dir_modified"),
        changes(&[(NotUpToDate, "a")])
    );
    assert_eq!(
        all("df_order_file_to_dir_dot"),
        changes(&[(NotUpToDate, "a"), (NotUpToDate, "a.txt")])
    );
    // A staged entry below the directory is reported for itself, not as an untracked file.
    assert_eq!(
        all("df_staged_addition_dir_to_file"),
        changes(&[(WouldOverwrite, "d/y")])
    );
    assert_eq!(
        all("df_intent_to_add_dir_to_file"),
        changes(&[
            (NotUpToDate, "d/y"),
            (WouldLoseUntrackedFiles, "d"),
            (NotUpToDate, "z"),
        ])
    );
}

/// A kept entry whose file was changed while its metadata stayed the same gets the size zero,
/// so that the change stays visible after the index is written, as git does.
#[test]
fn racily_clean_kept_entries_are_smudged() {
    for format in Format::ALL {
        let run = run_scenario(&Gitperoxide, "6h", format, Mode::Safe);
        assert_eq!(
            run.result,
            CheckoutResult::Ok {
                not_removed: Vec::new()
            }
        );
        assert_eq!(run.smudged, vec!["f".to_owned()], "{format:?}");
    }
}

/// Entries marked assume-unchanged are smudged too, as git does.
#[test]
fn racily_clean_kept_entries_marked_assume_unchanged_are_smudged() {
    for format in Format::ALL {
        for driver in [&GitCli as &dyn Driver, &Gitperoxide] {
            let run = run_scenario(driver, "6h_assume_unchanged", format, Mode::Safe);
            assert_eq!(
                run.smudged,
                vec!["f".to_owned()],
                "{format:?} {}",
                driver.name()
            );
        }
    }
}

/// With Force, git writes the touched file `k` of `co6_kept_touched` again with the same bytes,
/// as the new attributes convert its blob to them. gitperoxide keeps the file and smudges its
/// entry, so that `git status` shows the change that the new attributes make.
#[test]
fn kept_touched_file_that_converts_the_same_is_not_written_again() {
    for format in Format::ALL {
        let run = run_scenario(&Gitperoxide, "co6_kept_touched", format, Mode::Force);
        assert_eq!(
            run.result,
            CheckoutResult::Ok {
                not_removed: Vec::new()
            },
            "{format:?}"
        );
        assert_eq!(
            run.identities_after.get("k"),
            run.identities_before.get("k"),
            "{format:?}: 'k' was written again"
        );
        assert!(
            run.smudged.contains(&"k".to_owned()),
            "{format:?}: {:?}",
            run.smudged
        );
        assert!(
            run.after.status.contains(" .M ") && run.after.status.contains(" k\n"),
            "{format:?}: {}",
            run.after.status
        );
    }
}

/// Give the file `path` of `repo` the modification time `time`.
fn set_file_mtime(repo: &Repo, path: &str, time: std::time::SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(repo.path.join(path))
        .and_then(|file| file.set_modified(time))
        .expect("set the modification time");
}

/// A repository whose tracked file `k`, which the target does not change, has the filter
/// `rec`, with the entry of `k` racily clean (`racy`) or touched. Each test defines `rec`.
#[cfg(unix)]
fn repo_with_filtered_file(format: Format, racy: bool) -> Repo {
    let files = |a: &'static str| -> Vec<Entry<'static>> {
        vec![
            (File, ".gitattributes", "k filter=rec\n"),
            (File, "a", a),
            (File, "k", "k\n"),
        ]
    };
    let repo = Repo::new(format, &files("a\n"), &files("a\nchanged\n"));
    if racy {
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        set_file_mtime(&repo, "k", future);
        git::output(&repo.path, &["update-index", "-q", "--refresh"]);
    } else {
        let past = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        set_file_mtime(&repo, "k", past);
    }
    repo
}

/// gitperoxide never runs a filter driver: not to compare a file whose entry is racily clean
/// or touched, nor to write one. The drivers leave a marker file outside the worktree when they
/// run, and behave as `cat` otherwise. A touched file to which a driver applies is not
/// supported with Force, which would write it again; a racily clean one is kept, as its content
/// matches its blob. git would run the drivers, so it is not compared.
#[cfg(unix)]
#[test]
fn filter_drivers_are_never_run() {
    for key in ["clean", "smudge", "process"] {
        for racy in [false, true] {
            for format in Format::ALL {
                for mode in Mode::ALL {
                    let context = format!("{key} racy={racy} {format:?} {mode:?}");
                    let repo = repo_with_filtered_file(format, racy);
                    let marker = repo._dir.path().join("marker");
                    let command = format!("touch '{}'; cat", marker.display());
                    repo.git(&["config", &format!("filter.rec.{key}"), &command]);
                    let result =
                        checkout_with_gitperoxide(&repo.path, &repo.target_commit, mode, false);
                    assert!(!marker.exists(), "{context}: a driver ran");
                    let refused = mode == Mode::Force && !racy;
                    match result {
                        Ok(_) => assert!(!refused, "{context}: succeeded"),
                        Err(checkout::Error::Unsupported(message)) => assert!(
                            refused && message.contains("the filter driver 'rec'"),
                            "{context}: {message}"
                        ),
                        Err(err) => panic!("{context}: {err:?}"),
                    }
                }
            }
        }
    }
}

/// Like [`filter_drivers_are_never_run`], with the driver defined outside the repository's
/// configuration, as the system or global configuration may define it, here by the caller when
/// opening the repository.
#[cfg(unix)]
#[test]
fn filter_drivers_of_other_configuration_are_never_run() {
    for racy in [false, true] {
        for format in Format::ALL {
            for mode in Mode::ALL {
                let context = format!("racy={racy} {format:?} {mode:?}");
                let repo = repo_with_filtered_file(format, racy);
                let marker = repo._dir.path().join("marker");
                let setting = format!("filter.rec.clean=touch '{}'; cat", marker.display());
                let opened = gitperoxide::gix::open_opts(
                    &repo.path,
                    gitperoxide::gix::open::Options::isolated().config_overrides([setting]),
                )
                .expect("open repository");
                let target = gitperoxide::gix::ObjectId::from_hex(repo.target_commit.as_bytes())
                    .expect("valid object id");
                let mode_of = match mode {
                    Mode::Safe => checkout::Mode::Safe,
                    Mode::Force => checkout::Mode::Force,
                };
                let interrupt = std::sync::atomic::AtomicBool::new(false);
                let result = checkout::tree(&opened, target, mode_of)
                    .execute(&mut gitperoxide::gix::progress::Discard, &interrupt);
                assert!(!marker.exists(), "{context}: a driver ran");
                let refused = mode == Mode::Force && !racy;
                assert_eq!(
                    matches!(result, Err(checkout::Error::Unsupported(_))),
                    refused,
                    "{context}: {result:?}"
                );
            }
        }
    }
}

/// gix reads only part of the configuration of a repository it does not fully trust, which git
/// refuses to work in. The owner of a repository cannot be changed in a test, so the trust is
/// given when opening it.
#[test]
fn repositories_that_gix_does_not_fully_trust_are_not_supported() {
    for mode in [checkout::Mode::Safe, checkout::Mode::Force] {
        let repo = Repo::new(Format::Sha1, BASE, &[(File, "a", "a\nchanged\n")]);
        let opened = gitperoxide::gix::open_opts(
            &repo.path,
            gitperoxide::gix::open::Options::isolated()
                .with_enforced_trust(gitperoxide::gix::sec::Trust::Reduced),
        )
        .expect("open repository");
        let target = gitperoxide::gix::ObjectId::from_hex(repo.target_commit.as_bytes())
            .expect("valid object id");
        let before = Snapshot::take(&repo.path);
        let interrupt = std::sync::atomic::AtomicBool::new(false);
        let result = checkout::tree(&opened, target, mode)
            .execute(&mut gitperoxide::gix::progress::Discard, &interrupt);
        assert!(
            matches!(&result, Err(checkout::Error::Unsupported(message))
                if message.contains("does not fully trust")),
            "{mode:?}: {result:?}"
        );
        assert_eq!(Snapshot::take(&repo.path), before, "{mode:?}");
    }
}

/// With `text` and neither `eol` nor `core.eol`, gix and Git for Windows write CRLF on Windows
/// (`co6_text_native` compares them); elsewhere both write LF.
#[test]
fn native_line_endings() {
    let run = run_scenario(&Gitperoxide, "co6_text_native", Format::Sha1, Mode::Safe);
    let a = run
        .after
        .worktree
        .iter()
        .find(|item| item.path == "a")
        .expect("a is written");
    let expected: &[u8] = if cfg!(windows) {
        b"l1\r\nl2\r\n"
    } else {
        b"l1\nl2\n"
    };
    assert!(
        matches!(&a.kind, snapshot::ItemKind::File { content, .. } if content == expected),
        "{:?}",
        a.kind
    );
}

/// On Windows, a repository opened with gix's default options reads the system configuration of
/// Git for Windows and its `etc/gitattributes`. A checkout must not be refused because of them.
/// The test prints both, as a record of what the runner's installation has.
#[cfg(windows)]
#[test]
fn configuration_of_git_for_windows_is_accepted() {
    let system = std::process::Command::new("git")
        .args(["config", "--system", "--list", "--show-origin"])
        .output()
        .expect("run git");
    eprintln!(
        "git config --system --list:\n{}",
        String::from_utf8_lossy(&system.stdout)
    );
    let exec_path = std::process::Command::new("git")
        .arg("--exec-path")
        .output()
        .expect("run git");
    let exec_path = std::path::PathBuf::from(String::from_utf8_lossy(&exec_path.stdout).trim());
    // `<prefix>/libexec/git-core`, with the attributes in `<prefix>/etc/gitattributes`.
    if let Some(prefix) = exec_path.parent().and_then(Path::parent) {
        let attributes = prefix.join("etc").join("gitattributes");
        eprintln!(
            "{}:\n{}",
            attributes.display(),
            std::fs::read_to_string(&attributes).unwrap_or_else(|err| err.to_string())
        );
    }
    for mode in [checkout::Mode::Safe, checkout::Mode::Force] {
        let repo = Repo::new(Format::Sha1, BASE, &[(File, "a", "a\nchanged\n")]);
        let opened = gitperoxide::gix::open(&repo.path).expect("open repository");
        let target = gitperoxide::gix::ObjectId::from_hex(repo.target_commit.as_bytes())
            .expect("valid object id");
        let interrupt = std::sync::atomic::AtomicBool::new(false);
        let result = checkout::tree(&opened, target, mode)
            .execute(&mut gitperoxide::gix::progress::Discard, &interrupt);
        assert!(result.is_ok(), "{mode:?}: {result:?}");
    }
}

/// Give the index file of `repo` the modification time `time`, which decides whether its entries
/// are racily clean.
fn set_index_mtime(repo: &Repo, time: std::time::SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(repo.index_path())
        .and_then(|file| file.set_modified(time))
        .expect("set the modification time of the index");
}

/// `git status --porcelain` once the entries of the index are no longer racily clean: the index
/// gets a modification time after those of the files, as when a later second has come.
fn status_once_not_racy(repo: &Repo) -> String {
    set_index_mtime(
        repo,
        std::time::SystemTime::now() + std::time::Duration::from_secs(600),
    );
    repo.git(&["--no-optional-locks", "status", "--porcelain"])
}

/// A racily clean file to which a clean filter driver applies that changes it: git compares it
/// through the driver, finds it changed and keeps showing it (` M k`). gitperoxide does not run
/// the driver, so it smudges the kept entry, and `git status` shows the change once the entry is
/// no longer racily clean, in both modes.
#[cfg(unix)]
#[test]
fn racy_files_that_a_clean_driver_changes_stay_shown_as_changed() {
    for format in Format::ALL {
        for mode in Mode::ALL {
            let context = format!("{format:?} {mode:?}");
            let files = |a: &'static str| -> Vec<Entry<'static>> {
                vec![
                    (File, ".gitattributes", "k filter=up\n"),
                    (File, "a", a),
                    (File, "k", "k\n"),
                ]
            };
            let repo = Repo::new(format, &files("a\n"), &files("a\nchanged\n"));
            repo.git(&["config", "filter.up.clean", "tr a-z A-Z"]);
            // The index gets the modification time of `k`, so that its entry is racily clean.
            let k_time = std::fs::metadata(repo.path.join("k"))
                .and_then(|metadata| metadata.modified())
                .expect("modification time");
            set_index_mtime(&repo, k_time);
            let before = repo.git(&["--no-optional-locks", "status", "--porcelain"]);
            assert!(
                before.lines().any(|line| line == " M k"),
                "{context}: {before}"
            );
            let result = checkout_with_gitperoxide(&repo.path, &repo.target_commit, mode, false);
            assert!(result.is_ok(), "{context}: {result:?}");
            assert!(
                snapshot::smudged_entries(&repo.path).contains(&"k".to_owned()),
                "{context}: 'k' is not smudged"
            );
            let after = status_once_not_racy(&repo);
            assert!(
                after.lines().any(|line| line == " M k"),
                "{context}: {after}"
            );
        }
    }
}

/// Like `co6_racy_edited` with `core.trustCTime` at its default: the same-size edit of a racily
/// clean file changes its status change time in another second. Whether or not the kept entry is
/// smudged, `git status` shows the change once the entry is no longer racily clean, as git does.
#[test]
fn racy_edits_that_change_the_status_change_time_stay_shown_as_changed() {
    use std::io::Write;

    for format in Format::ALL {
        let repo = Repo::new(
            format,
            &[(File, "a", "a\n"), (File, "k", "k\n")],
            &[(File, "a", "a\nchanged\n"), (File, "k", "k\n")],
        );
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        set_file_mtime(&repo, "k", future);
        git::output(&repo.path, &["update-index", "-q", "--refresh"]);
        // The status change time is compared in whole seconds.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::File::options()
            .write(true)
            .open(repo.path.join("k"))
            .and_then(|mut file| file.write_all(b"K\n"))
            .expect("write in place, keeping the size");
        set_file_mtime(&repo, "k", future);
        let result = checkout_with_gitperoxide(&repo.path, &repo.target_commit, Mode::Safe, false);
        assert!(result.is_ok(), "{format:?}: {result:?}");
        let after = status_once_not_racy(&repo);
        assert!(
            after.lines().any(|line| line == " M k"),
            "{format:?}: {after}"
        );
    }
}

/// Run the test `name`, which does nothing otherwise, in a process with the environment `env`.
fn in_child(name: &str, env: &[(&str, &Path)]) {
    let mut cmd = std::process::Command::new(std::env::current_exe().expect("the test binary"));
    git::isolate(&mut cmd);
    // The options decide whether system attribute files are read; this one leaves them out.
    let out = cmd
        .env("GIT_ATTR_NOSYSTEM", "1")
        .args(["--exact", name, "--nocapture"])
        .envs(env.iter().copied())
        .output()
        .expect("run the test binary");
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Lines of the global attribute file that git cannot read are ignored, and the others apply. No
/// scenario, as git names the file, which is in a temporary directory, in warnings.
#[test]
fn invalid_lines_of_the_global_attribute_file_are_ignored() {
    let lines = "!a -text\na a/b\n[attr]b/c text\na builtin_x -text\n* text eol=crlf\n\
                 a -text c/d\n";
    let target = [(File, "a", "x\n")];
    let repos = [(); 2].map(|()| {
        let repo = Repo::new(Format::Sha1, BASE, &target);
        std::fs::write(repo.path.join(".git/attrs"), lines).expect("write attributes");
        repo.git(&["config", "core.attributesFile", ".git/attrs"]);
        repo
    });
    let [theirs, ours] = &repos;
    theirs.git(&["read-tree", "-m", "-u", "HEAD", &theirs.target_commit]);
    checkout_with_gitperoxide(&ours.path, &ours.target_commit, Mode::Safe, false)
        .expect("checked out");
    for repo in &repos {
        let content = std::fs::read_to_string(repo.path.join("a")).expect("read a file");
        assert_eq!(content, "x\r\n");
    }
}

/// The global attribute file is recognized in the worktree whatever the case of its name, also
/// where `core.ignoreCase` does not tell that the filesystem folds case, and through a symbolic
/// link to the worktree.
#[test]
fn a_global_attribute_file_that_is_removed_is_recognized_by_other_names() {
    let head = [(File, "a", "a\n"), (File, "attrs", "* text eol=crlf\n")];
    let target = [(File, "a", "a\nchanged\n")];
    let check = |repo: &Repo, value: &str| {
        repo.git(&["config", "core.attributesFile", value]);
        for mode in Mode::ALL {
            let result = checkout_with_gitperoxide(&repo.path, &repo.target_commit, mode, false);
            assert!(
                matches!(&result, Err(checkout::Error::Unsupported(message))
                    if message.contains("the global attribute file")),
                "{value} {mode:?}: {result:?}"
            );
        }
    };
    let repo = Repo::new(Format::Sha1, &head, &target);
    repo.git(&["config", "core.ignoreCase", "false"]);
    check(&repo, "ATTRS");
    #[cfg(unix)]
    {
        let link = repo._dir.path().join("link");
        std::os::unix::fs::symlink(&repo.path, &link).expect("create a symbolic link");
        check(&repo, link.join("attrs").to_str().expect("UTF-8"));
    }
}

/// Without `core.symlinks`, a checkout that only removes the global attribute file converts
/// nothing if the index has no symbolic link.
#[test]
fn a_global_attribute_file_is_removed_without_symbolic_links() {
    let head = [(File, "a", "a\n"), (File, "attrs", "* text eol=crlf\n")];
    let repo = Repo::new(Format::Sha1, &head, &[(File, "a", "a\n")]);
    repo.git(&["config", "core.symlinks", "false"]);
    repo.git(&["config", "core.attributesFile", "attrs"]);
    checkout_with_gitperoxide(&repo.path, &repo.target_commit, Mode::Safe, false)
        .expect("checked out");
    assert!(!repo.path.join("attrs").exists());
}

const CHILD_REPOSITORY: &str = "GITPEROXIDE_TEST_REPOSITORY";
const CHILD_ISOLATED: &str = "GITPEROXIDE_TEST_ISOLATED";

/// Checks out `target` with gix's default options, or isolated ones, in the process of
/// [`in_child()`].
#[test]
fn child_checkout() {
    use gitperoxide::gix;

    let Some(path) = std::env::var_os(CHILD_REPOSITORY) else {
        return;
    };
    let options = if std::env::var_os(CHILD_ISOLATED).is_some() {
        gix::open::Options::isolated()
    } else {
        gix::open::Options::default()
    };
    let repo = gix::open_opts(Path::new(&path), options).expect("open");
    let target = repo.rev_parse_single("target").expect("target").detach();
    let interrupt = std::sync::atomic::AtomicBool::new(false);
    checkout::tree(&repo, target, checkout::Mode::Safe)
        .execute(&mut gix::progress::Discard, &interrupt)
        .expect("checked out");
}

/// Without `core.attributesFile`, the file in the configuration directory of the user applies as
/// with git, which takes an empty `XDG_CONFIG_HOME` as none. Isolated options leave it out, as
/// they leave out the global configuration.
#[test]
fn the_default_global_attribute_file_applies() {
    let dirs = tempfile::tempdir().expect("create temporary directory");
    let (home, xdg) = (dirs.path().join("home"), dirs.path().join("xdg"));
    for (dir, line) in [
        (home.join(".config"), "a text eol=crlf\n"),
        (xdg.clone(), "b text eol=crlf\n"),
    ] {
        std::fs::create_dir_all(dir.join("git")).expect("create directory");
        std::fs::write(dir.join("git").join("attributes"), line).expect("write attributes");
    }
    let empty = Path::new("");
    for (config_home, isolated, expected) in [
        (xdg.as_path(), false, ["x\n", "x\r\n"]),
        (empty, false, ["x\r\n", "x\n"]),
        (xdg.as_path(), true, ["x\n", "x\n"]),
        (empty, true, ["x\n", "x\n"]),
    ] {
        let target = [(File, "a", "x\n"), (File, "b", "x\n")];
        let env = [("HOME", home.as_path()), ("XDG_CONFIG_HOME", config_home)];
        let read = |repo: &Repo| {
            ["a", "b"]
                .map(|name| std::fs::read_to_string(repo.path.join(name)).expect("read a file"))
        };
        let ours = Repo::new(Format::Sha1, BASE, &target);
        ours.git(&["tag", "target", &ours.target_commit]);
        let path = ours.path.clone();
        let mut child = env.to_vec();
        child.push((CHILD_REPOSITORY, &path));
        if isolated {
            child.push((CHILD_ISOLATED, empty));
        }
        in_child("child_checkout", &child);
        assert_eq!(read(&ours), expected, "{config_home:?} isolated={isolated}");
        if !isolated {
            let theirs = Repo::new(Format::Sha1, BASE, &target);
            let mut cmd = std::process::Command::new("git");
            git::isolate(&mut cmd);
            let out = cmd
                .current_dir(&theirs.path)
                .envs(env)
                .args(["read-tree", "-m", "-u", "HEAD", &theirs.target_commit])
                .output()
                .expect("run git");
            assert!(out.status.success(), "{out:?}");
            assert_eq!(read(&theirs), expected, "git with {config_home:?}");
        }
    }
}

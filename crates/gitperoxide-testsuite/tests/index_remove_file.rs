//! Removing entries together with their files, and entries of submodules.
//!
//! Scenarios where git agrees run with the git CLI and with gitperoxide, each in a repository made
//! the same way, and compare the index, the worktree and `git status`. Refusals check that the
//! index file and the worktree stay as they were.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

use gitperoxide::gix;
use gitperoxide::gix::objs::tree::EntryKind;
use gitperoxide::index::{self, Error, Outcome, Prepare};
use gitperoxide_testsuite::driver;
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::snapshot::Snapshot;

type Config<'a> = &'a [(&'a str, &'a str)];
type Change<'a> = &'a dyn Fn(&Path);
const NONE: Config<'static> = &[];

fn repository(dir: &Path, name: &str, format: Format, config: Config<'_>) -> PathBuf {
    let path = dir.join(name);
    git::init(&path, format, false);
    for (key, value) in config {
        git::run(&path, &["config", key, value]);
    }
    path
}

fn write(repo: &Path, path: &str, content: &str) {
    let file = repo.join(path);
    std::fs::create_dir_all(file.parent().expect("a parent")).expect("create directories");
    std::fs::write(file, content).expect("write a file");
}

fn commit_all(repo: &Path) {
    git::run(repo, &["add", "-A"]);
    git::run(
        repo,
        &["commit", "--quiet", "--allow-empty", "-m", "commit"],
    );
}

fn delete(repo: &Path, path: &str) {
    std::fs::remove_file(repo.join(path)).expect("remove a file");
}

/// Give the file another modification time, so that metadata proves nothing about it.
fn outdate(repo: &Path, path: &str) {
    std::fs::File::options()
        .write(true)
        .open(repo.join(path))
        .and_then(|file| file.set_modified(SystemTime::now() - Duration::from_secs(1000)))
        .expect("set the modification time");
}

/// Put a blob of each content into the index at `path`, with its stage.
fn stage(repo: &Path, path: &str, stages: &[(u32, &str)]) {
    let mut info = String::new();
    for (stage, content) in stages {
        let id = git::run_with(
            repo,
            &["hash-object", "-w", "--stdin"],
            content.as_bytes(),
            &[],
        );
        info.push_str(&format!("100644 {id} {stage}\t{path}\n"));
    }
    git::run_with(
        repo,
        &["update-index", "--index-info"],
        info.as_bytes(),
        &[],
    );
}

fn execute(update: Prepare<'_>) -> Result<Outcome, Error> {
    update.execute(&mut gix::progress::Discard, &AtomicBool::new(false))
}

fn remove<'repo>(repo: &'repo gix::Repository, paths: &[&str]) -> Prepare<'repo> {
    paths.iter().fold(index::update(repo), |update, path| {
        update.remove_file(*path)
    })
}

/// Compare what `git rm`, with `-f` if `force`, and gitperoxide leave.
#[track_caller]
fn same(config: Config<'_>, setup: impl Fn(&Path), paths: &[&str], force: bool) {
    for format in Format::ALL {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let theirs = repository(dir.path(), "theirs", format, config);
        let ours = repository(dir.path(), "ours", format, config);
        setup(&theirs);
        setup(&ours);
        let mut args = vec!["--literal-pathspecs", "rm", "--quiet"];
        if force {
            args.push("-f");
        }
        args.push("--");
        args.extend(paths);
        git::run(&theirs, &args);
        let outcome = execute(remove(&driver::open(&ours), paths).discard_changes(force))
            .unwrap_or_else(|err| panic!("{paths:?}: {err}: {err:?}"));
        assert!(outcome.not_removed.is_empty(), "{outcome:?}");
        assert_eq!(Snapshot::take(&ours), Snapshot::take(&theirs), "{paths:?}");
    }
}

/// Check that `run` fails with an error that `matches`, and changes nothing.
#[track_caller]
fn refused_with(
    config: Config<'_>,
    setup: impl Fn(&Path),
    run: impl Fn(&gix::Repository) -> Result<Outcome, Error>,
    matches: impl Fn(&Error) -> bool,
) {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, config);
    setup(&repo);
    let index = repo.join(".git/index");
    let before = std::fs::read(&index).expect("an index");
    let files = Snapshot::take(&repo);
    // Taking the snapshot may refresh the index.
    std::fs::write(&index, &before).expect("restore the index");
    let err = run(&driver::open(&repo)).expect_err("a failure");
    assert!(matches(&err), "{err}: {err:?}");
    assert_eq!(std::fs::read(&index).expect("an index"), before);
    assert!(!repo.join(".git/index.lock").exists());
    assert_eq!(Snapshot::take(&repo), files);
}

#[track_caller]
fn refused(
    config: Config<'_>,
    setup: impl Fn(&Path),
    path: &str,
    matches: impl Fn(&Error) -> bool,
) {
    refused_with(
        config,
        setup,
        |repo| execute(remove(repo, &[path])),
        matches,
    );
}

fn unsupported(err: &Error) -> bool {
    matches!(err, Error::Unsupported(_))
}

fn staged(err: &Error) -> bool {
    matches!(err, Error::StagedChanges(_))
}

fn local(err: &Error) -> bool {
    matches!(err, Error::LocalChanges(_))
}

/// `file` with one line, committed.
fn committed(repo: &Path) {
    write(repo, "file", "1\n");
    write(repo, "other", "other\n");
    commit_all(repo);
}

#[test]
fn files_are_deleted_with_their_entries() {
    let setup = |repo: &Path| {
        for path in ["file", "a/b/c/file", "a/x", "kept/d/file", "gone/d/file"] {
            write(repo, path, "1\n");
        }
        commit_all(repo);
        write(repo, "kept/untracked", "1\n");
        // Whatever is staged, what is gone was deleted already.
        write(repo, "gone/d/file", "2\n");
        git::run(repo, &["add", "gone"]);
        delete(repo, "gone/d/file");
    };
    let paths = ["file", "a/b/c/file", "kept/d/file", "gone/d/file"];
    same(NONE, setup, &paths, false);
    same(NONE, setup, &paths, true);
    refused(NONE, setup, "a/b", |err| {
        matches!(err, Error::NotInIndex(_))
    });

    let replaced = |repo: &Path| {
        write(repo, "dir/file", "1\n");
        commit_all(repo);
        std::fs::remove_dir_all(repo.join("dir")).expect("remove a directory");
        write(repo, "dir", "a file\n");
    };
    same(NONE, replaced, &["dir/file"], false);
}

#[test]
fn files_whose_metadata_proves_nothing_are_compared() {
    let setup = |repo: &Path| {
        write(repo, ".gitattributes", "*.txt text eol=crlf\n");
        write(repo, "a.txt", "1\r\n2\r\n");
        write(repo, "b", "1\n");
        commit_all(repo);
        for path in ["a.txt", "b"] {
            outdate(repo, path);
        }
    };
    same(NONE, setup, &["a.txt", "b"], false);
}

#[test]
fn changes_are_not_lost() {
    let modified = |repo: &Path| {
        committed(repo);
        write(repo, "file", "changed\n");
    };
    refused(NONE, modified, "file", local);
    same(NONE, modified, &["file"], true);

    let added = |repo: &Path| {
        modified(repo);
        git::run(repo, &["add", "file"]);
    };
    refused(NONE, added, "file", staged);
    same(NONE, added, &["file"], true);

    let both = |repo: &Path| {
        added(repo);
        write(repo, "file", "changed again\n");
    };
    refused(NONE, both, "file", staged);
    same(NONE, both, &["file"], true);

    let new = |repo: &Path| {
        committed(repo);
        write(repo, "new", "1\n");
        git::run(repo, &["add", "new"]);
    };
    refused(NONE, new, "new", staged);
    same(NONE, new, &["new"], true);

    let intended = |repo: &Path| {
        committed(repo);
        write(repo, "new", "1\n");
        git::run(repo, &["add", "-N", "new"]);
    };
    refused(NONE, intended, "new", local);
    same(NONE, intended, &["new"], true);

    // Git does not look at these.
    let assumed = |repo: &Path| {
        committed(repo);
        git::run(repo, &["update-index", "--assume-unchanged", "file"]);
        write(repo, "file", "changed\n");
    };
    refused(NONE, assumed, "file", local);
    let skipped = |repo: &Path| {
        committed(repo);
        git::run(repo, &["update-index", "--skip-worktree", "file"]);
    };
    refused(NONE, skipped, "file", unsupported);

    // Each setting is for its own operation.
    refused_with(
        NONE,
        modified,
        |repo| execute(remove(repo, &["file"]).discard_staged(true)),
        local,
    );
    refused_with(
        NONE,
        both,
        |repo| execute(index::update(repo).remove("file").discard_changes(true)),
        staged,
    );
}

/// Git compares whole seconds, and this change is within one.
#[test]
fn a_change_within_a_second_is_found() {
    let setup = |repo: &Path| {
        write(repo, "file", "1\n");
        let file = std::fs::File::options()
            .write(true)
            .open(repo.join("file"))
            .expect("open a file");
        let time = SystemTime::UNIX_EPOCH + Duration::new(1_600_000_000, 1000);
        file.set_modified(time).expect("set the modification time");
        commit_all(repo);
        std::fs::write(repo.join("file"), "2\n").expect("write a file");
        file.set_modified(time + Duration::from_micros(5))
            .expect("set the modification time");
    };
    // So that the time of the last change of the metadata does not tell either.
    let config = &[("core.trustCTime", "false")];
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, config);
    setup(&repo);
    assert_eq!(git::run(&repo, &["status", "--porcelain"]), "");
    refused(config, setup, "file", local);
}

#[test]
fn conflicts_that_are_being_resolved_are_not_lost() {
    let setup = |content: &'static str| {
        move |repo: &Path| {
            committed(repo);
            git::run(repo, &["update-index", "--force-remove", "file"]);
            stage(repo, "file", &[(1, "1\n"), (2, "ours\n"), (3, "theirs\n")]);
            write(repo, "file", content);
        }
    };
    refused(NONE, setup("resolved\n"), "file", local);
    same(NONE, setup("resolved\n"), &["file"], true);
    same(NONE, setup("theirs\n"), &["file"], false);
    // One side deleted what the other changed.
    let deleted = |repo: &Path| {
        committed(repo);
        git::run(repo, &["update-index", "--force-remove", "file"]);
        stage(repo, "file", &[(1, "1\n"), (3, "theirs\n")]);
        write(repo, "file", "theirs\n");
    };
    same(NONE, deleted, &["file"], false);
    let gone = |repo: &Path| {
        setup("ours\n")(repo);
        delete(repo, "file");
    };
    same(NONE, gone, &["file"], false);
}

#[test]
fn what_is_not_the_tracked_file_is_not_deleted() {
    let directory = |repo: &Path| {
        committed(repo);
        delete(repo, "file");
        write(repo, "file/untracked", "1\n");
    };
    refused(NONE, directory, "file", unsupported);
    refused_with(
        NONE,
        directory,
        |repo| execute(remove(repo, &["file"]).discard_changes(true)),
        unsupported,
    );

    let submodule = |repo: &Path| {
        committed(repo);
        let id = "1".repeat(40);
        let info = format!("160000,{id},sub");
        git::run(repo, &["update-index", "--add", "--cacheinfo", &info]);
    };
    refused(NONE, submodule, "sub", unsupported);
    let populated = |repo: &Path| {
        submodule(repo);
        write(repo, "sub/file", "1\n");
    };
    refused_with(
        NONE,
        populated,
        |repo| execute(remove(repo, &["sub"]).discard_changes(true)),
        unsupported,
    );

    // An index may have any name.
    let invalid = |repo: &Path| {
        committed(repo);
        std::fs::create_dir_all(repo.join(".git/empty")).expect("create a directory");
        let index = repo.join(".git/index");
        write(repo, "ngit/empty/x", "1\n");
        git::run(repo, &["add", "ngit"]);
        std::fs::remove_dir_all(repo.join("ngit")).expect("remove a directory");
        let mut data = std::fs::read(&index).expect("an index");
        let at = data
            .windows(5)
            .position(|name| name == b"ngit/")
            .expect("the entry");
        data[at] = b'.';
        let end = data.len() - 20;
        let id = {
            let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
            hasher.update(&data[..end]);
            hasher.try_finalize().expect("a hash")
        };
        data[end..].copy_from_slice(id.as_slice());
        std::fs::write(&index, data).expect("write the index");
    };
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    invalid(&repo);
    let err = execute(remove(&driver::open(&repo), &[".git/empty/x"])).expect_err("refused");
    assert!(matches!(err, Error::InvalidPath { .. }), "{err:?}");
    assert!(repo.join(".git/empty").exists());
}

#[cfg(unix)]
#[test]
fn nothing_is_deleted_through_a_symbolic_link() {
    use std::os::unix::fs::symlink;
    let setup = |repo: &Path| {
        write(repo, "dir/file", "1\n");
        commit_all(repo);
        std::fs::rename(repo.join("dir"), repo.join("moved")).expect("rename a directory");
        symlink("moved", repo.join("dir")).expect("create a link");
    };
    let beyond = |err: &Error| matches!(err, Error::Beyond { .. });
    refused(NONE, setup, "dir/file", beyond);
    refused_with(
        NONE,
        setup,
        |repo| execute(remove(repo, &["dir/file"]).discard_changes(true)),
        beyond,
    );
    let dangling = |repo: &Path| {
        setup(repo);
        std::fs::remove_dir_all(repo.join("moved")).expect("remove a directory");
    };
    same(NONE, dangling, &["dir/file"], false);

    // A link itself is deleted, and not what it leads to.
    let link = |repo: &Path| {
        write(repo, "target/file", "1\n");
        symlink("target", repo.join("link")).expect("create a link");
        symlink("target/file", repo.join("changed")).expect("create a link");
        commit_all(repo);
        delete(repo, "changed");
        symlink("elsewhere", repo.join("changed")).expect("create a link");
    };
    same(NONE, link, &["link"], false);
    refused(NONE, link, "changed", local);

    let executable = |repo: &Path| {
        use std::os::unix::fs::PermissionsExt;
        committed(repo);
        std::fs::set_permissions(repo.join("file"), PermissionsExt::from_mode(0o755))
            .expect("set permissions");
    };
    refused(NONE, executable, "file", local);
    same(NONE, executable, &["file"], true);

    let fifo = |repo: &Path| {
        committed(repo);
        delete(repo, "file");
        let made = std::process::Command::new("mkfifo")
            .arg(repo.join("file"))
            .status()
            .expect("run mkfifo");
        assert!(made.success());
    };
    refused(NONE, fifo, "file", local);
    same(NONE, fifo, &["file"], true);
}

#[cfg(unix)]
#[test]
fn files_that_cannot_be_deleted_are_reported() {
    use std::os::unix::fs::PermissionsExt;
    let set_mode = |path: &Path, mode| {
        std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).expect("set permissions");
    };
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    committed(&repo);
    write(&repo, "locked/file", "1\n");
    commit_all(&repo);
    set_mode(&repo.join("locked"), 0o555);
    if std::fs::write(repo.join("locked/probe"), "").is_ok() {
        // Permissions do not apply to root.
        return;
    }
    let outcome = execute(remove(&driver::open(&repo), &["locked/file", "file"]));
    set_mode(&repo.join("locked"), 0o755);
    let outcome = outcome.expect("removed");
    let paths: Vec<_> = outcome.not_removed.iter().map(|it| &it.path).collect();
    assert_eq!(paths, ["locked/file"]);
    assert_eq!(git::run(&repo, &["ls-files"]), "other");
    assert!(repo.join("locked/file").exists());
    assert!(!repo.join("file").exists());
}

#[test]
fn a_failure_deletes_nothing() {
    let missing = |err: &Error| matches!(err, Error::NotInIndex(_));
    refused_with(
        NONE,
        committed,
        |repo| execute(remove(repo, &["file", "nowhere"])),
        missing,
    );
    refused_with(
        NONE,
        committed,
        |repo| execute(remove(repo, &["file", "file"])),
        missing,
    );
    refused_with(
        NONE,
        committed,
        |repo| remove(repo, &["file"]).execute(&mut gix::progress::Discard, &AtomicBool::new(true)),
        |err| matches!(err, Error::Interrupted),
    );
    // They would add what is about to be deleted.
    for number in 0..3 {
        let add = |repo: &gix::Repository| {
            let update = remove(repo, &["file"]);
            execute(match number {
                0 => update.add("other"),
                1 => update.add_all([""; 0]),
                _ => update.update_tracked([""; 0]),
            })
        };
        refused_with(NONE, committed, add, unsupported);
    }

    // A worktree that is gone does not mean that its files were deleted.
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    committed(&repo);
    git::run(&repo, &["worktree", "add", "--quiet", "../linked"]);
    let linked = dir.path().join("linked");
    let opened = driver::open(&linked);
    let index = std::fs::read(opened.index_path()).expect("an index");
    std::fs::rename(&linked, dir.path().join("moved")).expect("move the worktree");
    let err = execute(remove(&opened, &["file"])).expect_err("refused");
    assert!(matches!(err, Error::Worktree { path: None, .. }), "{err:?}");
    assert_eq!(std::fs::read(opened.index_path()).expect("an index"), index);
}

#[test]
fn a_filter_driver_runs_only_if_allowed() {
    let setup = |repo: &Path| {
        write(repo, ".gitattributes", "*.x filter=x\n");
        write(repo, "a.x", "1\n");
        write(repo, "plain", "1\n");
        commit_all(repo);
        outdate(repo, "a.x");
    };
    let config = &[("filter.x.clean", "cat")];
    refused(config, setup, "a.x", unsupported);
    same(config, setup, &["a.x"], true);
    for (clean, unchanged) in [("cat", true), ("cat && echo 2 >>plain", false)] {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
        setup(&repo);
        git::run(&repo, &["config", "filter.x.clean", clean]);
        let opened = driver::open(&repo);
        let result = execute(remove(&opened, &["plain", "a.x"]).run_filters(true));
        if unchanged {
            assert!(result.expect("removed").not_removed.is_empty());
            assert_eq!(git::run(&repo, &["ls-files"]), ".gitattributes");
        } else {
            // It was changed after it was compared.
            let err = result.expect_err("refused");
            assert!(matches!(err, Error::Worktree { .. }), "{err:?}");
            assert!(repo.join("plain").exists() && repo.join("a.x").exists());
            assert_eq!(git::run(&repo, &["ls-files"]), ".gitattributes\na.x\nplain");
        }
    }
}

#[test]
fn an_interruption_deletes_nothing() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    write(&repo, ".gitattributes", "*.x filter=x\n");
    write(&repo, "a.x", "1\n");
    committed(&repo);
    outdate(&repo, "a.x");
    let index = std::fs::read(repo.join(".git/index")).expect("an index");
    // The driver tells that it runs, which it does after the first file was compared.
    let running = dir.path().join("running");
    let clean = format!(": >{} && exec sleep 60", git::shell_path(&running));
    git::run(&repo, &["config", "filter.x.clean", &clean]);
    let opened = driver::open(&repo);
    let interrupt = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            let start = std::time::Instant::now();
            while !running.exists() && start.elapsed() < Duration::from_secs(30) {
                std::thread::sleep(Duration::from_millis(20));
            }
            interrupt.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        remove(&opened, &["file", "a.x"])
            .run_filters(true)
            .execute(&mut gix::progress::Discard, &interrupt)
    });
    let err = result.expect_err("interrupted");
    assert!(matches!(err, Error::Interrupted), "{err:?}");
    assert!(running.exists());
    assert_eq!(
        std::fs::read(repo.join(".git/index")).expect("an index"),
        index
    );
    assert!(repo.join("file").exists() && repo.join("a.x").exists());
}

#[test]
fn an_entry_may_be_added_again() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let path = repository(dir.path(), "repo", Format::Sha1, NONE);
    committed(&path);
    let repo = driver::open(&path);
    write(&path, "file", "changed\n");
    let update = || {
        remove(&repo, &["file"]).discard_changes(true).add_entry(
            "file",
            EntryKind::Blob,
            id_of(&repo, "changed\n"),
        )
    };
    // The file that has the content is about to be deleted.
    let err = execute(update().remove("file")).expect_err("refused");
    assert!(staged(&err), "{err:?}");
    assert!(path.join("file").exists());
    execute(update()).expect("updated");
    assert_eq!(git::run(&path, &["show", ":file"]), "changed");
    assert!(!path.join("file").exists());

    // The file is deleted even if the index has the same entry again.
    let path = repository(dir.path(), "same", Format::Sha1, NONE);
    let info = |path: &Path| git::run(path, &["ls-files", "-s"]);
    write(&path, "file", "1\n");
    commit_all(&path);
    let repo = driver::open(&path);
    let zero = index::update(&repo).add_entry("file", EntryKind::Blob, id_of(&repo, "1\n"));
    execute(zero).expect("updated");
    let before = info(&path);
    let outcome =
        execute(remove(&repo, &["file"]).add_entry("file", EntryKind::Blob, id_of(&repo, "1\n")))
            .expect("updated");
    assert!(!outcome.changed);
    assert_eq!(info(&path), before);
    assert!(!path.join("file").exists());
}

fn id_of(repo: &gix::Repository, content: &str) -> gix::ObjectId {
    repo.write_blob(content).expect("write a blob").detach()
}

#[test]
fn names_for_the_same_file_are_refused() {
    let setup = |repo: &Path| {
        committed(repo);
        stage(repo, "FILE", &[(0, "1\n")]);
    };
    refused(&[("core.ignoreCase", "true")], setup, "file", unsupported);
}

#[cfg(target_os = "macos")]
#[test]
fn names_are_found_as_the_index_has_them() {
    let decomposed = "e\u{301}";
    let dir = tempfile::tempdir().expect("create temporary directory");
    for file in [true, false] {
        let repo = repository(dir.path(), &file.to_string(), Format::Sha1, NONE);
        git::run(&repo, &["config", "core.precomposeUnicode", "false"]);
        write(&repo, decomposed, "1\n");
        commit_all(&repo);
        git::run(&repo, &["config", "core.precomposeUnicode", "true"]);
        let opened = driver::open(&repo);
        execute(if file {
            index::update(&opened).remove_file(decomposed)
        } else {
            index::update(&opened).remove(decomposed)
        })
        .expect("removed");
        assert_eq!(git::run(&repo, &["ls-files"]), "");
        assert_eq!(repo.join(decomposed).exists(), !file);
    }
}

#[test]
fn submodules_are_removed_if_their_commit_is_checked_out() {
    let commit = |repo: &Path| {
        git::run(
            repo,
            &["commit", "--quiet", "--allow-empty", "-m", "commit"],
        );
    };
    // What to do with the submodule after it was added, and whether its entry can be removed.
    let cases: [(Change<'_>, bool); 6] = [
        (&|_| {}, true),
        (&|sub| write(sub, "file", "changed\n"), true),
        (&commit, false),
        (
            &|sub| {
                git::run(sub, &["checkout", "--quiet", "--orphan", "unborn"]);
            },
            false,
        ),
        (
            &|sub| std::fs::remove_dir_all(sub.join(".git")).expect("remove a directory"),
            false,
        ),
        (
            &|sub| std::fs::write(sub.join(".git/HEAD"), "broken\n").expect("write a file"),
            false,
        ),
    ];
    for (number, (change, removed)) in cases.into_iter().enumerate() {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
        committed(&repo);
        let sub = repo.join("sub");
        git::init(&sub, Format::Sha1, false);
        write(&sub, "file", "1\n");
        commit_all(&sub);
        git::run(&repo, &["add", "sub"]);
        change(&sub);
        match execute(index::update(&driver::open(&repo)).remove("sub")) {
            Ok(_) => assert!(removed, "{number}"),
            Err(err) => assert!(!removed && staged(&err), "{number}: {err:?}"),
        }
        assert!(sub.join("file").exists());
    }
}

/// The link needs the privilege to create symbolic links, as on the runners of GitHub.
#[cfg(windows)]
#[test]
fn entries_with_modes_that_windows_lacks_are_deleted() {
    use std::os::windows::fs::symlink_file;
    let config = &[("core.fileMode", "true")];
    let setup = |repo: &Path| {
        committed(repo);
        git::run(repo, &["update-index", "--chmod=+x", "file"]);
        git::run(repo, &["commit", "--quiet", "-m", "commit"]);
        assert!(git::run(repo, &["ls-files", "-s", "file"]).starts_with("100755 "));
    };
    // Git takes the mode for a change.
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, config);
    setup(&repo);
    let outcome = execute(remove(&driver::open(&repo), &["file"])).expect("removed");
    assert!(outcome.not_removed.is_empty());
    assert_eq!(git::run(&repo, &["ls-files"]), "other");
    assert!(!repo.join("file").exists());
    let changed = |repo: &Path| {
        setup(repo);
        write(repo, "file", "changed\n");
    };
    refused(config, changed, "file", unsupported);

    let dir = tempfile::tempdir().expect("create temporary directory");
    if symlink_file("file", dir.path().join("link")).is_err() {
        return;
    }
    let link = |repo: &Path| {
        committed(repo);
        symlink_file("file", repo.join("link")).expect("create a link");
        commit_all(repo);
    };
    same(&[("core.symlinks", "true")], link, &["link"], false);
}

#[cfg(windows)]
#[test]
fn open_files_and_files_below_a_junction_are_not_deleted() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    committed(&repo);
    // FILE_SHARE_READ | FILE_SHARE_WRITE, without FILE_SHARE_DELETE.
    let open = std::fs::File::options()
        .read(true)
        .share_mode(3)
        .open(repo.join("file"))
        .expect("open a file");
    let outcome = execute(remove(&driver::open(&repo), &["file", "other"])).expect("removed");
    drop(open);
    let paths: Vec<_> = outcome.not_removed.iter().map(|it| &it.path).collect();
    assert_eq!(paths, ["file"]);
    assert!(repo.join("file").exists() && !repo.join("other").exists());

    let junction = |repo: &Path| {
        write(repo, "dir/file", "1\n");
        commit_all(repo);
        std::fs::rename(repo.join("dir"), repo.join("moved")).expect("rename a directory");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J", "dir", "moved"])
            .current_dir(repo)
            .status()
            .expect("run cmd");
        assert!(made.success());
    };
    refused(NONE, junction, "dir/file", |err| {
        matches!(err, Error::Beyond { .. })
    });
}

//! Entries of the index taken back to those of a tree: `git reset -- <paths>`.
//!
//! Scenarios in which both do the same run with the git CLI and with gitperoxide, each in a
//! repository made the same way, and compare what they leave. The others check what gitperoxide
//! does, or that it left the index file as it was, and what git does instead.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

use gitperoxide::gix;
use gitperoxide::index::{self, Error, Outcome, Prepare};
use gitperoxide_testsuite::driver;
use gitperoxide_testsuite::fetch::Repo;
use gitperoxide_testsuite::git::{self, EntryKind, Format};
use gitperoxide_testsuite::snapshot::{self, Snapshot};

const EVERYTHING: &[&str] = &[];

fn write(repo: &Repo, path: &str, content: &str) {
    let file = repo.path.join(path);
    std::fs::create_dir_all(file.parent().expect("a parent")).expect("create directories");
    std::fs::write(file, content).expect("write a file");
}

fn remove(repo: &Repo, path: &str) {
    let path = repo.path.join(path);
    if path.is_dir() {
        std::fs::remove_dir_all(path).expect("remove a directory");
    } else {
        std::fs::remove_file(path).expect("remove a file");
    }
}

fn commit_all(repo: &Repo) {
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "--quiet", "--allow-empty", "-m", "commit"]);
}

/// Two commits, the first with the tag `v1`, which has another `f`, and the file `t` and the
/// directory `was`, where the second has the directory `t` and the file `was`.
fn base(repo: &Repo) {
    write(repo, "f", "1\n");
    write(repo, "t", "file\n");
    write(repo, "was/x", "x\n");
    write(repo, "same", "s\n");
    commit_all(repo);
    repo.git(&["tag", "-a", "-m", "tag", "v1"]);
    remove(repo, "t");
    remove(repo, "was");
    write(repo, "f", "2\n");
    write(repo, "t/x", "x\n");
    write(repo, "was", "file\n");
    write(repo, "dir/a", "a\n");
    write(repo, "dir/sub/b", "b\n");
    write(repo, "gone", "g\n");
    commit_all(repo);
}

/// Changes that are staged: a changed, a new, a removed and a renamed file.
fn staged(repo: &Repo) {
    base(repo);
    write(repo, "f", "changed\n");
    write(repo, "dir/a", "changed\n");
    write(repo, "new", "n\n");
    write(repo, "dir/new", "n\n");
    std::fs::rename(repo.path.join("dir/sub/b"), repo.path.join("moved")).expect("rename");
    remove(repo, "gone");
    repo.git(&["add", "-A"]);
    write(repo, "f", "changed again\n");
}

fn own(
    repo: &Repo,
    tree_ish: Option<&str>,
    patterns: &[&str],
    options: impl Fn(Prepare<'_>) -> Prepare<'_>,
) -> Result<Outcome, Error> {
    let id = tree_ish.map(|name| gix::ObjectId::from_hex(repo.id(name).as_bytes()).expect("an id"));
    let repo = driver::open(&repo.path);
    let update = options(index::update(&repo));
    let patterns = patterns.iter().copied();
    match id {
        Some(id) => update.reset_to(id, patterns),
        None => update.unstage(patterns),
    }
    .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
}

fn git_reset(repo: &Repo, tree_ish: Option<&str>, patterns: &[&str]) {
    let mut args = vec!["reset", "--quiet", "--no-refresh"];
    args.extend(tree_ish);
    args.push("--");
    // Without paths, git resets `HEAD`, too.
    args.extend(if patterns.is_empty() {
        &["."]
    } else {
        patterns
    });
    repo.git(&args);
}

fn init(dir: &Path, name: &str, format: Format, setup: impl Fn(&Repo)) -> Repo {
    let repo = Repo::init(&dir.join(name), format, false);
    setup(&repo);
    repo
}

/// Compare what git and gitperoxide leave in repositories made by `setup`, with both object formats
/// where everything is selected.
#[track_caller]
fn same(setup: impl Fn(&Repo), tree_ish: Option<&str>, patterns: &[&str]) {
    let formats = if patterns.is_empty() {
        &Format::ALL[..]
    } else {
        &[Format::Sha1]
    };
    for &format in formats {
        let what = format!("{} {tree_ish:?} {patterns:?}", format.as_str());
        let dir = tempfile::tempdir().expect("create temporary directory");
        let theirs = init(dir.path(), "git", format, &setup);
        let ours = init(dir.path(), "own", format, &setup);
        let before = Snapshot::take(&ours.path);
        git_reset(&theirs, tree_ish, patterns);
        let outcome = own(&ours, tree_ish, patterns, |update| update)
            .unwrap_or_else(|err| panic!("{what}: {err}: {err:?}"));
        let after = Snapshot::take(&ours.path);
        assert_eq!(after, Snapshot::take(&theirs.path), "{what}");
        assert_eq!(outcome.changed, after != before, "{what}");
        assert_eq!(ours.state(), theirs.state(), "{what}");
        assert!(ours.leftovers().is_empty(), "{what}");
    }
}

/// Check that gitperoxide fails with an error that `matches` and leaves the index file.
#[track_caller]
fn refused(
    setup: impl Fn(&Repo),
    tree_ish: Option<&str>,
    patterns: &[&str],
    options: impl Fn(Prepare<'_>) -> Prepare<'_>,
    matches: impl Fn(&Error) -> bool,
) {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, setup);
    let index = repo.git_dir.join("index");
    let before = std::fs::read(&index).ok();
    let err = own(&repo, tree_ish, patterns, options).expect_err("a failure");
    assert!(matches(&err), "{patterns:?}: {err}: {err:?}");
    assert_eq!(std::fs::read(&index).ok(), before);
    assert!(repo.leftovers().is_empty());
}

/// What `git ls-files` prints with `args`, in one line.
fn listed(repo: &Repo, args: &[&str]) -> String {
    repo.git(&[&["ls-files"], args].concat()).replace('\n', " ")
}

#[test]
fn staged_changes_are_taken_back() {
    for patterns in [
        EVERYTHING,
        &["."],
        &["f"],
        &["new"],
        // Entries that were removed come back.
        &["gone"],
        &["dir/sub"],
        &["dir"],
        &["dir/", "moved"],
        &["*n*"],
        &["dir/*", ":!dir/new"],
        &[":!dir"],
        &[":(icase)GONE"],
        &[":(glob)*"],
        &["same"],
    ] {
        same(staged, None, patterns);
    }
}

#[test]
fn entries_become_those_of_a_tree() {
    for tree_ish in ["v1", "HEAD~1", "HEAD~1^{tree}", "HEAD"] {
        same(staged, Some(tree_ish), EVERYTHING);
    }
    for patterns in [&["f"][..], &["t", "was"], &["dir"], &["same", "new"]] {
        same(staged, Some("v1"), patterns);
    }
}

#[test]
fn before_the_first_commit_entries_are_removed() {
    let unborn = |repo: &Repo| {
        for path in ["a", "dir/b", "dir/c"] {
            write(repo, path, "content\n");
        }
        repo.git(&["add", "-A"]);
    };
    for patterns in [EVERYTHING, &["a"], &["dir"]] {
        same(unborn, None, patterns);
    }
}

#[test]
fn a_pattern_has_to_match_an_entry_or_a_path_of_the_tree() {
    for (patterns, unmatched) in [
        (&["nowhere"][..], "nowhere"),
        (&["f", "no*"], "no*"),
        (&["F"], "F"),
        (&["f/"], "f/"),
    ] {
        refused(
            staged,
            None,
            patterns,
            |update| update,
            |err| matches!(err, Error::Unmatched(given) if given == unmatched),
        );
        // Git ignores them.
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = init(dir.path(), "git", Format::Sha1, staged);
        git_reset(&repo, None, patterns);
    }
    // A path that is left out again was matched.
    same(staged, None, &["dir/a", ":!dir"]);
    refused(
        staged,
        None,
        &["../f"],
        |update| update,
        |err| matches!(err, Error::InvalidPattern { .. }),
    );
}

#[test]
fn what_leads_to_no_tree_is_refused() {
    for tree_ish in ["HEAD:f", "blob-tag"] {
        let setup = |repo: &Repo| {
            staged(repo);
            repo.git(&["tag", "-a", "-m", "tag", "blob-tag", "HEAD:f"]);
        };
        refused(
            setup,
            Some(tree_ish),
            EVERYTHING,
            |update| update,
            |err| matches!(err, Error::Objects(_)),
        );
    }
}

/// Entries that are the same as those of the tree keep their marks, others only skip-worktree.
#[test]
fn marks_are_kept_as_git_keeps_them() {
    let marked = |repo: &Repo| {
        staged(repo);
        let paths = ["f", "same", "new", "dir/a"];
        for flag in ["--skip-worktree", "--assume-unchanged"] {
            let (first, second) = paths.split_at(2);
            let paths = if flag == "--skip-worktree" {
                first
            } else {
                second
            };
            repo.git(&[&["update-index", flag], paths].concat());
        }
        repo.git(&["update-index", "--assume-unchanged", "was"]);
    };
    for patterns in [EVERYTHING, &["f"], &["same"], &["new", "was"], &["dir"]] {
        same(marked, None, patterns);
    }
    same(marked, Some("v1"), EVERYTHING);
}

#[test]
fn files_added_with_intent_to_add_are_taken_back() {
    let intended = |repo: &Repo| {
        base(repo);
        write(repo, "new", "n\n");
        repo.git(&["rm", "--quiet", "--cached", "gone"]);
        repo.git(&["add", "-N", "new", "gone"]);
    };
    for patterns in [EVERYTHING, &["new"], &["gone"]] {
        same(intended, None, patterns);
    }
}

/// An empty file is what an intent-to-add entry has, so git leaves the entry.
#[test]
fn an_intended_file_that_is_empty_in_the_tree_becomes_an_entry() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let setup = |repo: &Repo| {
        write(repo, "empty", "");
        commit_all(repo);
        repo.git(&["rm", "--quiet", "--cached", "empty"]);
        write(repo, "empty", "content\n");
        repo.git(&["add", "-N", "empty"]);
    };
    let theirs = init(dir.path(), "git", Format::Sha1, setup);
    let ours = init(dir.path(), "own", Format::Sha1, setup);
    git_reset(&theirs, None, &["empty"]);
    own(&ours, None, &["empty"], |update| update).expect("unstage");
    assert_eq!(Snapshot::take(&theirs.path).intent_to_add, ["empty"]);
    assert!(Snapshot::take(&ours.path).intent_to_add.is_empty());
    assert_eq!(ours.git(&["diff", "--cached", "--name-only"]), "");
    assert_eq!(ours.git(&["diff", "--name-only"]), "empty");
}

/// Put entries of the stages 1 to 3 at `path`.
fn unmerged(repo: &Repo, path: &str) {
    let mut info = format!("0 {} 0\t{path}\n", "0".repeat(repo.id("HEAD").len()));
    for stage in 1..=3 {
        let id = git::blob(&repo.path, format!("{stage}\n").as_bytes());
        info.push_str(&format!("100644 {id} {stage}\t{path}\n"));
    }
    git::run_with(
        &repo.path,
        &["update-index", "--index-info"],
        info.as_bytes(),
        &[],
    );
}

#[test]
fn conflicts_are_taken_back_where_they_are_selected() {
    let conflict = |repo: &Repo| {
        staged(repo);
        unmerged(repo, "f");
        unmerged(repo, "dir/theirs");
    };
    for patterns in [EVERYTHING, &["f"], &["dir/theirs"], &["dir/a"]] {
        same(conflict, None, patterns);
    }
}

/// The content of a submodule is left alone.
#[test]
fn submodules_are_taken_back() {
    let submodule = |repo: &Repo| {
        let format = if repo.git(&["rev-parse", "--show-object-format"]) == "sha1" {
            Format::Sha1
        } else {
            Format::Sha256
        };
        base(repo);
        let nested = Repo::init(&repo.path.join("sub"), format, false);
        write(&nested, "x", "1\n");
        commit_all(&nested);
        repo.git(&["-c", "advice.addEmbeddedRepo=false", "add", "sub"]);
        repo.git(&["commit", "--quiet", "-m", "submodule"]);
        write(&nested, "x", "2\n");
        commit_all(&nested);
        repo.git(&["add", "sub"]);
    };
    for patterns in [&["sub"][..], &["sub/"], EVERYTHING] {
        same(submodule, None, patterns);
    }
    same(submodule, Some("HEAD~1"), &["sub"]);
}

/// A staged file where the tree has a directory, and the other way round.
fn swapped(repo: &Repo) {
    base(repo);
    remove(repo, "t");
    remove(repo, "was");
    write(repo, "t", "staged\n");
    write(repo, "was/x", "staged\n");
    write(repo, "was/y", "staged\n");
    repo.git(&["add", "-A"]);
}

#[test]
fn files_and_directories_take_the_place_of_each_other() {
    for patterns in [EVERYTHING, &["t", "was"], &["t*"], &["was/*", "was"]] {
        same(swapped, None, patterns);
    }
    // `t` is the file of `HEAD~1`, and `HEAD` has `t/x`, which is not selected.
    same(base, Some("v1"), &[":(glob)t"]);
}

#[test]
fn staged_changes_that_are_not_selected_are_not_lost() {
    refused(
        swapped,
        None,
        &["t/x"],
        |update| update,
        |err| matches!(err, Error::StagedChanges(path) if path == "t"),
    );
    let dir = tempfile::tempdir().expect("create temporary directory");
    let theirs = init(dir.path(), "git", Format::Sha1, swapped);
    let ours = init(dir.path(), "own", Format::Sha1, swapped);
    git_reset(&theirs, None, &["t/x"]);
    own(&ours, None, &["t/x"], |update| update.discard_staged(true)).expect("unstage");
    assert_eq!(Snapshot::take(&ours.path), Snapshot::take(&theirs.path));
    for flag in ["--skip-worktree", "--assume-unchanged"] {
        let marked = |repo: &Repo| {
            swapped(repo);
            repo.git(&["update-index", flag, "t"]);
        };
        refused(
            marked,
            None,
            &["t/x"],
            |update| update.discard_staged(true),
            |err| matches!(err, Error::Unsupported(_)),
        );
    }
}

/// `t/x` is in `HEAD`, so that nothing is lost with it.
#[test]
fn entries_of_head_make_room() {
    same(base, Some("v1"), &["t", ":!t/x"]);
}

#[cfg(unix)]
#[test]
fn a_directory_that_was_replaced_by_a_link_is_taken_back() {
    let linked = |repo: &Repo| {
        base(repo);
        remove(repo, "dir");
        std::os::unix::fs::symlink("t", repo.path.join("dir")).expect("create a link");
        repo.git(&["add", "-A"]);
    };
    same(linked, None, &["dir"]);
}

/// The index is written with the metadata of entries that were not selected.
#[test]
fn a_change_as_old_as_the_index_is_still_found() {
    let setup = |repo: &Repo| {
        staged(repo);
        repo.git(&["config", "core.trustctime", "false"]);
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let set_modified = |path: &Path| {
            std::fs::File::options()
                .write(true)
                .open(path)
                .and_then(|file| file.set_modified(time))
                .expect("set the modification time");
        };
        set_modified(&repo.path.join("same"));
        repo.git(&["update-index", "-q", "--refresh"]);
        write(repo, "same", "t\n");
        set_modified(&repo.path.join("same"));
        set_modified(&repo.git_dir.join("index"));
        assert_eq!(repo.git(&["diff-files", "--name-only", "same"]), "same");
    };
    same(setup, None, &["new"]);
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, setup);
    own(&repo, None, &["new"], |update| update).expect("unstage");
    // Files that changed in the second of the update may be marked, too.
    let marked = snapshot::smudged_entries(&repo.path);
    assert!(marked.iter().any(|path| path == "same"), "{marked:?}");
}

/// A file is added with the attributes that the index has after what came before.
#[test]
fn a_file_added_afterwards_gets_the_attributes_that_came_back() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let setup = |repo: &Repo| {
        write(repo, ".gitattributes", "*.txt text\n");
        commit_all(repo);
        remove(repo, ".gitattributes");
        repo.git(&["add", "-A"]);
        write(repo, "a.txt", "line\r\n");
    };
    let ours = init(dir.path(), "own", Format::Sha1, setup);
    let theirs = init(dir.path(), "git", Format::Sha1, setup);
    // The options come first, so what `own` adds has nothing left to do.
    own(&ours, None, &[".gitattributes"], |update| {
        update.unstage([".gitattributes"]).add("a.txt")
    })
    .expect("unstage and add");
    git_reset(&theirs, None, &[".gitattributes"]);
    theirs.git(&["add", "a.txt"]);
    assert_eq!(Snapshot::take(&ours.path), Snapshot::take(&theirs.path));
    assert_eq!(ours.id(":a.txt"), git::blob(&ours.path, b"line\n"));
}

/// Names that differ in case only are different paths of the index.
#[test]
fn a_renamed_case_is_taken_back() {
    let renamed = |repo: &Repo| {
        let tree = git::tree(&repo.path, &[(EntryKind::File, "Foo", "foo\n")]);
        let commit = git::commit_tree(&repo.path, &tree, &[], "commit");
        repo.git(&["update-ref", "refs/heads/main", &commit]);
        repo.git(&["config", "core.ignoreCase", "true"]);
        let id = git::blob(&repo.path, b"foo\n");
        let info = format!("100644 {id} 0\tfoo\n");
        git::run_with(
            &repo.path,
            &["update-index", "--index-info"],
            info.as_bytes(),
            &[],
        );
    };
    for patterns in [&["Foo"][..], &["foo"], &["Foo", "foo"]] {
        same(renamed, None, patterns);
    }
}

#[test]
fn only_the_hook_that_git_runs_is_refused() {
    let hook = |repo: &Repo, name: &str| {
        let path = repo.git_dir.join("hooks").join(name);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create hooks");
        std::fs::write(&path, "#!/bin/sh\n").expect("write a hook");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).expect("chmod");
        }
    };
    let index_hook = |repo: &Repo| {
        staged(repo);
        hook(repo, "post-index-change");
    };
    refused(
        index_hook,
        None,
        EVERYTHING,
        |update| update,
        |err| matches!(err, Error::Unsupported(what) if what.contains("post-index-change")),
    );
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, index_hook);
    own(&repo, None, EVERYTHING, |update| update.skip_hooks(true)).expect("unstage");
    assert_eq!(listed(&repo, &["-t", "gone"]), "H gone");
    let repo = init(dir.path(), "other", Format::Sha1, |repo| {
        staged(repo);
        hook(repo, "post-checkout");
        hook(repo, "reference-transaction");
    });
    own(&repo, None, EVERYTHING, |update| update).expect("unstage");
}

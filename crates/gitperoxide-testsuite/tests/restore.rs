//! Files of the worktree taken back to those of the index or of a tree, compared with
//! `git restore`, each in a repository made the same way.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

use gitperoxide::checkout::{self, Error, Outcome, Restore};
use gitperoxide::{gix, index};
use gitperoxide_testsuite::driver;
use gitperoxide_testsuite::fetch::Repo;
use gitperoxide_testsuite::git::{self, EntryKind, Format, ReflogLine};
use gitperoxide_testsuite::snapshot::{self, FileIdentity, Snapshot};

use EntryKind::File;

/// What to restore, and from what: a revision, or with `None`, what git takes by default.
#[derive(Debug, Clone, Copy)]
struct Way {
    source: Option<&'static str>,
    staged: bool,
}

/// `git restore`
const WORKTREE: Way = Way {
    source: None,
    staged: false,
};
/// `git restore --staged --worktree`
const BOTH: Way = Way {
    source: None,
    staged: true,
};

/// `git restore --source=<rev>`
const fn from(rev: &'static str) -> Way {
    Way {
        source: Some(rev),
        staged: false,
    }
}

/// `git restore --source=<rev> --staged --worktree`
const fn both_from(rev: &'static str) -> Way {
    Way {
        source: Some(rev),
        staged: true,
    }
}

const WAYS: &[Way] = &[WORKTREE, BOTH, from("v1"), both_from("v1")];

fn write(repo: &Repo, path: &str, content: &str) {
    let file = repo.path.join(path);
    std::fs::create_dir_all(file.parent().expect("a parent")).expect("create directories");
    std::fs::write(file, content).expect("write a file");
}

fn remove(repo: &Repo, path: &str) {
    let path = repo.path.join(path);
    let metadata = std::fs::symlink_metadata(&path).expect("something to remove");
    if metadata.is_dir() {
        std::fs::remove_dir_all(path).expect("remove a directory");
    } else {
        std::fs::remove_file(path).expect("remove a file");
    }
}

fn read(repo: &Repo, path: &str) -> String {
    std::fs::read_to_string(repo.path.join(path)).expect("a file")
}

fn commit_all(repo: &Repo) {
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "--quiet", "--allow-empty", "-m", "commit"]);
}

/// Give a file the modification time `seconds` after the epoch.
fn set_modified(file: &Path, seconds: u64) {
    std::fs::File::options()
        .write(true)
        .open(file)
        .and_then(|file| file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)))
        .expect("set the modification time");
}

/// Record the metadata of files that are older than the index, so that none is racy. Each call for
/// a repository needs another time, as git does not record a change of only the nanoseconds.
fn settle(repo: &Repo, seconds: u64) {
    for path in repo
        .git(&["-c", "core.quotePath=false", "ls-files"])
        .lines()
    {
        let file = repo.path.join(path);
        if std::fs::symlink_metadata(&file).is_ok_and(|metadata| metadata.is_file()) {
            set_modified(&file, seconds);
        }
    }
    repo.git(&["update-index", "-q", "--refresh"]);
}

/// Two commits, the first with the tag `v1`. It lacks some files, and has others.
fn base(repo: &Repo) {
    write(repo, "f", "1\n");
    write(repo, "same", "s\n");
    write(repo, "old/x", "x\n");
    write(repo, "dir/a", "a1\n");
    commit_all(repo);
    repo.git(&["tag", "-a", "-m", "tag", "v1"]);
    remove(repo, "old");
    write(repo, "f", "2\n");
    write(repo, "dir/a", "a2\n");
    write(repo, "dir/sub/b", "b\n");
    write(repo, "gone", "g\n");
    write(repo, "touched", "t\n");
    write(repo, "blocked", "b\n");
    commit_all(repo);
    settle(repo, 1_600_000_000);
}

/// Files that were changed, removed, staged, touched, or replaced by a directory.
fn dirty(repo: &Repo) {
    base(repo);
    write(repo, "dir/a", "staged\n");
    write(repo, "added", "staged\n");
    repo.git(&["add", "dir/a", "added"]);
    settle(repo, 1_600_000_100);
    write(repo, "dir/a", "changed\n");
    write(repo, "f", "changed\n");
    remove(repo, "gone");
    remove(repo, "dir/sub");
    set_modified(&repo.path.join("touched"), 1_650_000_000);
    remove(repo, "blocked");
    write(repo, "blocked/untracked/file", "u\n");
    write(repo, "untracked", "u\n");
}

fn own(
    repo: &Repo,
    way: Way,
    patterns: &[&str],
    configure: impl FnOnce(Restore<'_>) -> Restore<'_>,
) -> Result<Outcome, Error> {
    let id = way
        .source
        .map(|rev| gix::ObjectId::from_hex(repo.id(rev).as_bytes()).expect("an id"));
    let repo = driver::open(&repo.path);
    let mut restore = checkout::restore(&repo, patterns.iter().copied()).staged(way.staged);
    if let Some(id) = id {
        restore = restore.source(id);
    }
    configure(restore).execute(&mut gix::progress::Discard, &AtomicBool::new(false))
}

fn git_restore(repo: &Repo, way: Way, patterns: &[&str]) -> Output {
    let source = way.source.map(|rev| format!("--source={}", repo.id(rev)));
    let mut args = vec!["restore", "--quiet"];
    args.extend(source.as_deref());
    if way.staged {
        args.extend(["--staged", "--worktree"]);
    }
    args.push("--");
    args.extend(patterns);
    git::output(&repo.path, &args)
}

/// What a restore may change.
#[derive(Debug, PartialEq, Eq)]
struct State {
    snapshot: Snapshot,
    reflogs: Vec<ReflogLine>,
    files: Vec<String>,
}

fn state(repo: &Repo) -> State {
    let mut files = snapshot::git_dir(&repo.path).files;
    files.sort();
    State {
        snapshot: Snapshot::take(&repo.path),
        reflogs: git::reflogs(&repo.git_dir),
        files,
    }
}

/// The files that were written again since `before`.
fn rewritten(
    repo: &Repo,
    before: &std::collections::BTreeMap<String, FileIdentity>,
) -> BTreeSet<String> {
    snapshot::file_identities(&repo.path)
        .into_iter()
        .filter(|(path, identity)| before.get(path) != Some(identity))
        .map(|(path, _)| path)
        .collect()
}

/// The unchanged files whose recorded metadata is another one.
fn stale(repo: &Repo) -> BTreeSet<String> {
    snapshot::stat_mismatches_of_unchanged_files(&repo.path)
        .into_iter()
        .filter_map(|line| line.split(": index").next().map(str::to_owned))
        .collect()
}

/// Check that both record the metadata of the same files. Those whose size is recorded as zero, so
/// that their content is compared, are left out: which ones depends on the time a test takes.
#[track_caller]
fn same_metadata(ours: &Repo, theirs: &Repo, what: &str) {
    let smudged: Vec<_> = [ours, theirs]
        .iter()
        .flat_map(|repo| snapshot::smudged_entries(&repo.path))
        .collect();
    let [ours, theirs] = [ours, theirs].map(|repo| {
        let mut paths = stale(repo);
        paths.retain(|path| !smudged.contains(path));
        paths
    });
    assert_eq!(ours, theirs, "{what}");
}

fn init(dir: &Path, name: &str, format: Format, setup: impl Fn(&Repo)) -> Repo {
    let repo = Repo::init(&dir.join(name), format, false);
    setup(&repo);
    repo
}

#[track_caller]
fn same_in(format: Format, setup: impl Fn(&Repo), way: Way, patterns: &[&str]) {
    let what = format!("{} {way:?} {patterns:?}", format.as_str());
    let dir = tempfile::tempdir().expect("create temporary directory");
    let [theirs, ours] = ["git", "own"].map(|name| init(dir.path(), name, format, &setup));
    let [their_files, our_files] =
        [&theirs, &ours].map(|repo| snapshot::file_identities(&repo.path));
    let out = git_restore(&theirs, way, patterns);
    assert!(out.status.success(), "{what}: {out:?}");
    let outcome = own(&ours, way, patterns, |restore| restore)
        .unwrap_or_else(|err| panic!("{what}: {err}: {err:?}"));
    assert_eq!(state(&ours), state(&theirs), "{what}");
    let ours_written = rewritten(&ours, &our_files);
    assert_eq!(ours_written, rewritten(&theirs, &their_files), "{what}");
    assert!(outcome.files_written >= ours_written.len(), "{what}");
    same_metadata(&ours, &theirs, &what);
    assert!(ours.leftovers().is_empty(), "{what}");
}

/// Restore in repositories made by `setup`, and check that git and gitperoxide leave the same, and
/// write the same files.
#[track_caller]
fn same(setup: impl Fn(&Repo), ways: &[Way], patterns: &[&str]) {
    for &way in ways {
        same_in(Format::Sha1, &setup, way, patterns);
    }
}

/// Check that gitperoxide fails with an error that `matches`, and changes nothing. The ways can
/// follow each other in one repository, as none leaves a trace.
#[track_caller]
fn refused_with(
    setup: impl Fn(&Repo),
    ways: &[Way],
    patterns: &[&str],
    configure: impl Fn(Restore<'_>) -> Restore<'_>,
    matches: impl Fn(&Error) -> bool,
) {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, setup);
    let index = repo.git_dir.join("index");
    let before = std::fs::read(&index).ok();
    let files = snapshot::file_identities(&repo.path);
    let worktree = snapshot::worktree(&repo.path);
    for &way in ways {
        let what = format!("{way:?} {patterns:?}");
        let err = own(&repo, way, patterns, &configure).expect_err("a failure");
        assert!(matches(&err), "{what}: {err}: {err:?}");
        assert_eq!(std::fs::read(&index).ok(), before, "{what}");
        assert_eq!(snapshot::file_identities(&repo.path), files, "{what}");
        assert_eq!(snapshot::worktree(&repo.path), worktree, "{what}");
        assert!(repo.leftovers().is_empty(), "{what}");
    }
}

#[track_caller]
fn refused(
    setup: impl Fn(&Repo),
    ways: &[Way],
    patterns: &[&str],
    matches: impl Fn(&Error) -> bool,
) {
    refused_with(setup, ways, patterns, |restore| restore, matches);
}

fn unsupported(part: &str) -> impl Fn(&Error) -> bool {
    move |err| matches!(err, Error::Unsupported(what) if what.contains(part))
}

fn is_unmerged(path: &str) -> impl Fn(&Error) -> bool {
    move |err| matches!(err, Error::UnmergedPath(at) if at == path)
}

fn unmatched(pattern: &str) -> impl Fn(&Error) -> bool {
    move |err| matches!(err, Error::Pattern(index::Error::Unmatched(given)) if given == pattern)
}

/// What git does, where gitperoxide does something else.
fn theirs(setup: impl Fn(&Repo), way: Way, patterns: &[&str]) -> (tempfile::TempDir, Repo, Output) {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "git", Format::Sha1, setup);
    let out = git_restore(&repo, way, patterns);
    (dir, repo, out)
}

#[cfg(unix)]
fn link(repo: &Repo, target: &str, path: &str) {
    std::os::unix::fs::symlink(target, repo.path.join(path)).expect("create a symbolic link");
}

// Files, and what is selected.

#[test]
fn everything_is_restored() {
    for format in Format::ALL {
        for &way in WAYS {
            same_in(format, dirty, way, &["."]);
        }
    }
}

#[test]
fn selected_files_are_restored() {
    for patterns in [
        &["f"][..],
        &["dir"],
        &["gone", "touched"],
        &["*e*"],
        &["dir/*", ":!dir/sub"],
        &[":!dir"],
        &["same"],
    ] {
        same(dirty, &[WORKTREE, BOTH], patterns);
    }
    for patterns in [
        &["f"][..],
        &["old"],
        &["dir"],
        &["added"],
        &["gone", "touched", "blocked"],
        &["same"],
    ] {
        same(dirty, &[from("v1"), both_from("v1")], patterns);
    }
}

#[test]
fn a_tree_is_a_source_like_its_commit() {
    same(
        dirty,
        &[from("v1^{tree}"), both_from("HEAD^{tree}")],
        &["."],
    );
    for (rev, is_right) in [("HEAD:f", false), ("HEAD:dir", true)] {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = init(dir.path(), "own", Format::Sha1, dirty);
        let result = own(&repo, from(rev), &["a"], |restore| restore);
        if is_right {
            result.expect("restored from the directory");
            assert_eq!(read(&repo, "a"), "a2\n");
        } else {
            assert!(matches!(result, Err(Error::NotATree(_))), "{result:?}");
        }
    }
}

#[test]
fn a_pattern_has_to_match() {
    for (patterns, pattern) in [
        (&["nowhere"][..], "nowhere"),
        (&["f", "no*"], "no*"),
        (&["untracked"], "untracked"),
        (&["old"], "old"),
        (&["F"], "F"),
    ] {
        refused(dirty, &[WORKTREE, BOTH], patterns, unmatched(pattern));
        let (_dir, repo, out) = theirs(dirty, WORKTREE, patterns);
        assert!(!out.status.success());
        assert_eq!(read(&repo, "f"), "changed\n");
    }
    // Nor does the root match where there is nothing to select.
    let marked = |repo: &Repo| {
        write(repo, "a", "a\n");
        repo.git(&["add", "a"]);
        repo.git(&["update-index", "--skip-worktree", "a"]);
    };
    for setup in [marked, |_: &Repo| {}] {
        refused(setup, &[WORKTREE], &["."], unmatched("."));
        assert!(!theirs(setup, WORKTREE, &["."]).2.status.success());
    }
    refused(dirty, WAYS, &["../f"], |err| {
        matches!(err, Error::Pattern(index::Error::InvalidPattern { .. }))
    });
    refused(dirty, WAYS, &[], unsupported("without a pattern"));
}

/// An index that has nothing to change is not written.
#[test]
fn nothing_is_written_where_nothing_changes() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, base);
    let index = std::fs::read(repo.git_dir.join("index")).expect("an index");
    let files = snapshot::file_identities(&repo.path);
    for way in [WORKTREE, BOTH, from("HEAD"), both_from("HEAD")] {
        let outcome = own(&repo, way, &["."], |restore| restore).expect("nothing to do");
        assert_eq!((outcome.files_written, outcome.files_removed), (0, 0));
    }
    assert_eq!(
        std::fs::read(repo.git_dir.join("index")).expect("an index"),
        index
    );
    assert_eq!(snapshot::file_identities(&repo.path), files);
}

#[test]
fn staged_needs_a_commit_or_a_source() {
    let unborn = |repo: &Repo| {
        write(repo, "a", "staged\n");
        repo.git(&["add", "a"]);
        write(repo, "a", "changed\n");
    };
    same(unborn, &[WORKTREE], &["a"]);
    refused(unborn, &[BOTH], &["a"], |err| matches!(err, Error::Head(_)));
    assert!(!theirs(unborn, BOTH, &["a"]).2.status.success());
}

/// What cannot be removed stays, and is reported.
#[test]
fn a_directory_at_the_path_of_a_removed_file_stays() {
    let replaced = |repo: &Repo| {
        base(repo);
        remove(repo, "gone");
        write(repo, "gone/untracked", "u\n");
    };
    for way in [from("v1"), both_from("v1")] {
        same(replaced, &[way], &["gone"]);
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = init(dir.path(), "own", Format::Sha1, replaced);
        let outcome = own(&repo, way, &["gone"], |restore| restore).expect("restored");
        let paths: Vec<_> = outcome.not_removed.iter().map(|it| &it.path).collect();
        assert_eq!(paths, ["gone"]);
        let repo = init(dir.path(), "submodule", Format::Sha1, with_submodule);
        let outcome = own(&repo, way, &["sub"], |restore| restore).expect("restored");
        let paths: Vec<_> = outcome.not_removed.iter().map(|it| &it.path).collect();
        assert_eq!(paths, ["sub"]);
    }
}

#[test]
fn a_repository_in_the_way_is_not_removed() {
    let nested = |repo: &Repo| {
        base(repo);
        remove(repo, "gone");
        Repo::init(&repo.path.join("gone"), Format::Sha1, false);
    };
    refused(
        nested,
        &[WORKTREE, BOTH],
        &["gone"],
        unsupported("repository"),
    );
}

// Marks of entries.

#[test]
fn assume_unchanged_files_are_restored() {
    let marked = |repo: &Repo| {
        dirty(repo);
        let paths = ["f", "touched", "same", "dir/a"];
        repo.git(&[&["update-index", "--assume-unchanged"], &paths[..]].concat());
    };
    same(marked, WAYS, &["."]);
    same(marked, WAYS, &["f"]);
}

#[test]
fn skip_worktree_files_are_left_alone() {
    let marked = |repo: &Repo| {
        dirty(repo);
        repo.git(&["update-index", "--skip-worktree", "f", "same", "gone"]);
    };
    same(marked, &[WORKTREE, BOTH], &["."]);
    same(marked, &[from("v1"), both_from("v1")], &["dir"]);
    for patterns in [&["f"][..], &["gone"]] {
        refused(marked, &[WORKTREE, BOTH], patterns, unmatched(patterns[0]));
    }
    // git takes the mark away, and writes the file.
    refused(
        marked,
        &[from("v1"), both_from("v1")],
        &["f"],
        unsupported("skip-worktree"),
    );
    refused(
        marked,
        &[from("v1"), both_from("v1")],
        &["."],
        unsupported("skip-worktree"),
    );
    let (_dir, repo, out) = theirs(marked, both_from("v1"), &["f"]);
    assert!(out.status.success());
    assert_eq!(read(&repo, "f"), "1\n");
}

/// git empties the file.
#[test]
fn a_file_added_with_intent_to_add_is_not_emptied() {
    let intended = |repo: &Repo| {
        base(repo);
        write(repo, "new", "content\n");
        repo.git(&["add", "-N", "new"]);
    };
    refused(
        intended,
        &[WORKTREE],
        &["new"],
        unsupported("intent-to-add"),
    );
    refused(intended, &[WORKTREE], &["."], unsupported("intent-to-add"));
    let (_dir, repo, out) = theirs(intended, WORKTREE, &["new"]);
    assert!(out.status.success());
    assert_eq!(read(&repo, "new"), "");
    same(intended, &[WORKTREE], &["f"]);
    // An empty file is not what the entry stands for.
    let empty = |repo: &Repo| {
        base(repo);
        write(repo, "e", "");
        commit_all(repo);
        repo.git(&["rm", "--quiet", "--cached", "e"]);
        write(repo, "e", "content\n");
        repo.git(&["add", "-N", "e"]);
    };
    same(empty, &[BOTH, from("HEAD"), both_from("HEAD")], &["e"]);
    // The tree does not have it, so it is removed.
    same(intended, &[BOTH, from("v1"), both_from("v1")], &["new"]);
}

// Conflicts.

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
fn conflicts_that_are_not_selected_stay() {
    let conflict = |repo: &Repo| {
        dirty(repo);
        unmerged(repo, "same");
        unmerged(repo, "theirs");
    };
    same(conflict, WAYS, &["f"]);
    same(conflict, WAYS, &["dir"]);
}

#[test]
fn a_conflict_is_restored_from_a_tree_that_has_the_path() {
    let conflict = |repo: &Repo| {
        dirty(repo);
        unmerged(repo, "f");
        unmerged(repo, "theirs");
    };
    same(conflict, &[BOTH, from("v1"), both_from("v1")], &["f"]);
    refused(conflict, &[WORKTREE], &["f", "same"], is_unmerged("f"));
    refused(conflict, WAYS, &["theirs"], is_unmerged("theirs"));
    let (_dir, repo, out) = theirs(conflict, WORKTREE, &["f", "same"]);
    assert!(!out.status.success());
    assert_eq!(read(&repo, "f"), "changed\n");
}

// Files and directories in the place of each other.

/// `t` is a file in `v1` and a directory in `HEAD`, and `was` the other way round.
fn swapped(repo: &Repo) {
    write(repo, "t", "file\n");
    write(repo, "was/x", "x\n");
    write(repo, "same", "s\n");
    commit_all(repo);
    repo.git(&["tag", "v1"]);
    remove(repo, "t");
    remove(repo, "was");
    write(repo, "t/x", "x\n");
    write(repo, "t/y", "y\n");
    write(repo, "was", "file\n");
    commit_all(repo);
    settle(repo, 1_600_000_000);
}

#[test]
fn files_and_directories_take_the_place_of_each_other() {
    same(swapped, &[from("v1"), both_from("v1")], &["."]);
    same(swapped, &[from("v1"), both_from("v1")], &["t", "was"]);
    let untracked = |repo: &Repo| {
        swapped(repo);
        write(repo, "t/sub/untracked", "u\n");
    };
    same(untracked, &[from("v1"), both_from("v1")], &["t"]);
}

/// git drops the entries that leave no room.
#[test]
fn entries_that_are_not_selected_are_not_dropped() {
    for patterns in [&["was/x"][..], &["t", ":!t/y"]] {
        refused(
            swapped,
            &[from("v1"), both_from("v1")],
            patterns,
            unsupported("not to be restored"),
        );
    }
    let (_dir, repo, out) = theirs(swapped, both_from("v1"), &["was/x"]);
    assert!(out.status.success());
    assert_eq!(repo.git(&["ls-files", "was"]), "was/x");
}

/// git removes the file, or the symbolic link.
#[test]
fn what_is_in_the_way_of_a_directory_is_not_removed() {
    let file = |repo: &Repo| {
        base(repo);
        remove(repo, "dir");
        write(repo, "dir", "untracked\n");
    };
    refused(
        file,
        &[WORKTREE, BOTH, from("v1")],
        &["dir/a"],
        unsupported("dir/a"),
    );
    let (_dir, repo, out) = theirs(file, WORKTREE, &["dir/a"]);
    assert!(out.status.success());
    assert_eq!(read(&repo, "dir/a"), "a2\n");
}

/// The index has the file `d`, and the worktree a directory, which git writes into.
#[test]
fn a_directory_at_the_path_of_a_tracked_file_is_not_written_into() {
    let setup = |repo: &Repo| {
        write(repo, "d/x", "x\n");
        commit_all(repo);
        repo.git(&["tag", "v1"]);
        remove(repo, "d");
        write(repo, "d", "file\n");
        commit_all(repo);
        remove(repo, "d");
        write(repo, "d/untracked", "u\n");
    };
    refused(
        setup,
        &[from("v1"), both_from("v1")],
        &["."],
        unsupported("is a file of the index"),
    );
    let (_dir, repo, out) = theirs(setup, from("v1"), &["."]);
    assert!(out.status.success());
    assert_eq!(read(&repo, "d/x"), "x\n");
}

#[cfg(unix)]
#[test]
fn special_files_are_not_removed_with_a_directory() {
    let setup = |repo: &Repo| {
        base(repo);
        remove(repo, "gone");
        std::fs::create_dir(repo.path.join("gone")).expect("create a directory");
        let status = std::process::Command::new("mkfifo")
            .arg(repo.path.join("gone/fifo"))
            .status()
            .expect("run mkfifo");
        assert!(status.success());
    };
    refused(setup, &[WORKTREE, BOTH], &["gone"], |err| {
        matches!(err, Error::Unsupported(_))
    });
}

/// A file that is not tracked is overwritten where the source has its path.
#[test]
fn an_untracked_file_at_a_path_of_the_tree_is_overwritten() {
    let setup = |repo: &Repo| {
        dirty(repo);
        write(repo, "old/x", "mine\n");
        write(repo, "old/other", "mine\n");
    };
    same(setup, &[from("v1"), both_from("v1")], &["old"]);
}

/// Paths to remove below a file are gone.
#[test]
fn nothing_is_removed_below_a_file() {
    let file = |repo: &Repo| {
        base(repo);
        remove(repo, "dir/sub");
        write(repo, "dir/sub", "untracked\n");
    };
    same(file, &[from("v1"), both_from("v1")], &["dir/sub"]);
}

#[cfg(unix)]
#[test]
fn links_in_the_way_are_not_followed() {
    let linked = |repo: &Repo| {
        base(repo);
        std::fs::rename(repo.path.join("dir"), repo.path.join("elsewhere")).expect("rename");
        link(repo, "elsewhere", "dir");
    };
    refused(linked, &[WORKTREE, BOTH], &["dir/a"], unsupported("dir/a"));
    let (_dir, repo, out) = theirs(linked, WORKTREE, &["dir/a"]);
    assert!(out.status.success());
    assert!(!repo.path.join("dir").is_symlink());
    same(linked, &[from("v1"), both_from("v1")], &["dir/sub"]);
}

// Modes and links.

#[cfg(unix)]
#[test]
fn modes_and_links_are_restored() {
    use std::os::unix::fs::PermissionsExt;
    let set_mode = |repo: &Repo, path: &str, mode: u32| {
        std::fs::set_permissions(repo.path.join(path), PermissionsExt::from_mode(mode))
            .expect("set permissions");
    };
    let setup = |repo: &Repo| {
        write(repo, "run", "r\n");
        set_mode(repo, "run", 0o755);
        write(repo, "plain", "p\n");
        write(repo, "file", "f\n");
        link(repo, "plain", "link");
        link(repo, "plain", "other");
        commit_all(repo);
        repo.git(&["tag", "v1"]);
        remove(repo, "other");
        write(repo, "other", "file\n");
        set_mode(repo, "plain", 0o755);
        commit_all(repo);
        settle(repo, 1_600_000_000);
        set_mode(repo, "run", 0o644);
        set_mode(repo, "plain", 0o644);
        remove(repo, "link");
        write(repo, "link", "a file\n");
        remove(repo, "file");
        link(repo, "plain", "file");
    };
    same(setup, WAYS, &["."]);
    same(setup, WAYS, &["link", "file"]);
    let without_links = |repo: &Repo| {
        setup(repo);
        repo.git(&["config", "core.symlinks", "false"]);
        repo.git(&["config", "core.fileMode", "false"]);
        // Otherwise, a mode counts as a change once its second is another one.
        repo.git(&["config", "core.trustctime", "false"]);
    };
    same(without_links, WAYS, &["."]);
}

/// git also takes a recorded size of zero for unknown content.
#[test]
fn a_file_that_was_emptied_is_found() {
    let emptied = |repo: &Repo| {
        write(repo, "f", "a\n");
        write(repo, "g", "g\n");
        commit_all(repo);
        repo.git(&["config", "core.trustctime", "false"]);
        settle(repo, 1_600_000_000);
        write(repo, "f", "b\n");
        set_modified(&repo.path.join("f"), 1_600_000_000);
        set_modified(&repo.git_dir.join("index"), 1_600_000_000);
        write(repo, "h", "h\n");
        repo.git(&["add", "h"]);
        assert_eq!(snapshot::smudged_entries(&repo.path), ["f"]);
        write(repo, "f", "");
        set_modified(&repo.path.join("f"), 1_600_000_000);
    };
    same(emptied, &[WORKTREE, BOTH], &["f"]);
}

/// The attribute file that is restored changes what an unselected file is compared with.
#[test]
fn a_change_by_restored_attributes_is_found() {
    let setup = |repo: &Repo, attributes: &str, content: &str| {
        write(repo, "a.txt", content);
        write(repo, ".gitattributes", "*.txt -text\n");
        commit_all(repo);
        repo.git(&["config", "core.trustctime", "false"]);
        settle(repo, 1_600_000_000);
        let id = git::blob(&repo.path, attributes.as_bytes());
        let info = format!("100644,{id},.gitattributes");
        repo.git(&["update-index", "--cacheinfo", &info]);
        repo.git(&["config", "filter.x.clean", "tr a b"]);
        set_modified(&repo.git_dir.join("index"), 1_600_000_000);
        // The file itself did not change.
        assert_eq!(repo.git(&["diff-files", "--name-only"]), ".gitattributes");
        // One that changed in the second of the restore counts as unknown.
        std::thread::sleep(Duration::from_millis(1100));
    };
    for (attributes, content) in [("*.txt text\n", "a\r\n"), ("*.txt filter=x\n", "a\n")] {
        let setup = |repo: &Repo| setup(repo, attributes, content);
        same(setup, &[WORKTREE], &[".gitattributes"]);
        let (_dir, repo, _) = theirs(setup, WORKTREE, &[".gitattributes"]);
        assert_eq!(repo.git(&["diff-files", "--name-only"]), "a.txt");
    }
}

/// git writes it without a look at the content.
#[cfg(unix)]
#[test]
fn an_unreadable_file_is_restored() {
    use std::os::unix::fs::PermissionsExt;
    let setup = |repo: &Repo| {
        base(repo);
        // Of the same size, so that only the content tells.
        write(repo, "f", "x\n");
        std::fs::set_permissions(repo.path.join("f"), PermissionsExt::from_mode(0o000))
            .expect("chmod");
    };
    let dir = tempfile::tempdir().expect("create temporary directory");
    for (index, way) in [WORKTREE, BOTH].into_iter().enumerate() {
        let repo = init(dir.path(), &index.to_string(), Format::Sha1, setup);
        own(&repo, way, &["f"], |restore| restore).expect("restored");
        assert_eq!(read(&repo, "f"), "2\n");
    }
}

/// The entries whose files changed at the same size and time as recorded are compared.
#[test]
fn a_change_as_old_as_the_index_is_found() {
    let racy = |repo: &Repo| {
        base(repo);
        repo.git(&["config", "core.trustctime", "false"]);
        for path in ["same", "touched"] {
            write(repo, path, "x\n");
            set_modified(&repo.path.join(path), 1_600_000_000);
        }
        set_modified(&repo.git_dir.join("index"), 1_600_000_000);
        write(repo, "f", "changed\n");
        assert_eq!(repo.git(&["diff-files", "--name-only"]), "f\nsame\ntouched");
    };
    same(racy, WAYS, &["f", "same"]);
    for way in WAYS {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = init(dir.path(), "own", Format::Sha1, racy);
        own(&repo, *way, &["f"], |restore| restore).expect("restored");
        let status = Snapshot::take(&repo.path).status;
        assert!(
            status.contains(" same\n") && status.contains(" touched\n"),
            "{status}"
        );
    }
}

// Submodules.

fn with_submodule(repo: &Repo) {
    base(repo);
    let format = if repo.git(&["rev-parse", "--show-object-format"]) == "sha1" {
        Format::Sha1
    } else {
        Format::Sha256
    };
    let nested = Repo::init(&repo.path.join("sub"), format, false);
    write(&nested, "x", "1\n");
    commit_all(&nested);
    repo.git(&["-c", "advice.addEmbeddedRepo=false", "add", "sub"]);
    repo.git(&["commit", "--quiet", "-m", "submodule"]);
}

#[test]
fn submodules_are_not_entered() {
    let moved = |repo: &Repo| {
        with_submodule(repo);
        let nested = Repo {
            path: repo.path.join("sub"),
            git_dir: repo.path.join("sub/.git"),
        };
        write(&nested, "x", "2\n");
        commit_all(&nested);
        repo.git(&["add", "sub"]);
        write(&nested, "x", "changed\n");
    };
    same(moved, &[WORKTREE, BOTH], &["sub"]);
    same(moved, &[WORKTREE, BOTH], &["."]);
    same(moved, &[from("v1"), both_from("v1")], &["sub"]);
    let missing = |repo: &Repo| {
        with_submodule(repo);
        remove(repo, "sub");
    };
    same(missing, WAYS, &["sub"]);
    let empty = |repo: &Repo| {
        missing(repo);
        std::fs::create_dir(repo.path.join("sub")).expect("create a directory");
    };
    same(empty, WAYS, &["sub"]);
}

/// The index has none, and the directory may be the one of a submodule.
#[test]
fn a_submodule_is_not_restored_into_files() {
    let setup = |repo: &Repo| {
        with_submodule(repo);
        repo.git(&["rm", "--quiet", "--cached", "sub"]);
    };
    refused(setup, &[from("HEAD"), BOTH], &["sub"], unsupported("sub"));
    let updated = |repo: &Repo| {
        with_submodule(repo);
        repo.git(&["config", "submodule.recurse", "true"]);
        write(repo, "f", "changed\n");
    };
    refused(
        updated,
        &[WORKTREE, BOTH],
        &["sub"],
        unsupported("submodule.recurse"),
    );
    same(updated, &[WORKTREE, BOTH], &["f"]);
}

/// The source has files in the directory of a submodule.
#[test]
fn files_are_not_written_into_a_submodule() {
    let setup = |repo: &Repo| {
        write(repo, "sub/y", "y\n");
        write(repo, "k", "k\n");
        commit_all(repo);
        repo.git(&["tag", "first"]);
        remove(repo, "sub");
        let nested = Repo::init(&repo.path.join("sub"), Format::Sha1, false);
        write(&nested, "x", "1\n");
        commit_all(&nested);
        repo.git(&["rm", "--quiet", "--cached", "sub/y"]);
        repo.git(&["-c", "advice.addEmbeddedRepo=false", "add", "sub"]);
        repo.git(&["commit", "--quiet", "-m", "submodule"]);
    };
    refused(
        setup,
        &[from("first"), both_from("first")],
        &["sub"],
        unsupported("sub"),
    );
}

// Attributes and line endings.

/// `HEAD` has files with line endings of `eol=lf`.
fn attributed(repo: &Repo) {
    write(repo, ".gitattributes", "* text eol=lf\n");
    write(repo, "l", "l\n");
    write(repo, "z/l", "z\n");
    commit_all(repo);
    repo.git(&["tag", "v1"]);
    settle(repo, 1_600_000_000);
}

/// The attributes are those that are there afterwards, so the files are not shown as changed.
#[test]
fn files_get_the_line_endings_of_the_attributes_that_stay() {
    let changed = |repo: &Repo| {
        attributed(repo);
        write(repo, ".gitattributes", "* text eol=crlf\n");
        for path in ["l", "z/l"] {
            write(repo, path, "changed\n");
        }
    };
    // The one of the worktree applies, as it stays.
    for patterns in [&["l"][..], &["l", "z/l"]] {
        same(changed, &[WORKTREE, BOTH, from("v1")], patterns);
    }
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, changed);
    own(&repo, WORKTREE, &["l"], |restore| restore).expect("restored");
    assert_eq!(read(&repo, "l"), "l\r\n");
    // This one is restored, too.
    same(changed, WAYS_FROM_HEAD, &["."]);
    let nested = |repo: &Repo| {
        attributed(repo);
        write(repo, "z/.gitattributes", "* text eol=crlf\n");
        write(repo, "z/l", "changed\n");
        write(repo, "l", "changed\n");
    };
    // It is not tracked.
    same(nested, WAYS_FROM_HEAD, &["l", "z/l"]);
}

const WAYS_FROM_HEAD: &[Way] = &[WORKTREE, BOTH, from("HEAD"), both_from("HEAD")];

#[test]
fn files_that_are_gone_or_touched_get_the_line_endings_of_the_attributes() {
    let crlf = |repo: &Repo| {
        attributed(repo);
        write(repo, ".gitattributes", "* text eol=crlf\n");
        commit_all(repo);
    };
    let gone = |repo: &Repo| {
        crlf(repo);
        for path in [".gitattributes", "l", "z"] {
            remove(repo, path);
        }
    };
    let touched = |repo: &Repo| {
        crlf(repo);
        for path in [".gitattributes", "l", "z/l"] {
            set_modified(&repo.path.join(path), 1_650_000_000);
        }
    };
    same(gone, WAYS_FROM_HEAD, &["."]);
    same(touched, WAYS_FROM_HEAD, &["."]);
}

#[test]
fn conversions_that_git_and_gix_do_in_another_way_are_refused() {
    let encoded = |repo: &Repo| {
        base(repo);
        write(repo, ".gitattributes", "f working-tree-encoding=UTF-16\n");
        write(repo, "f", "changed\n");
        write(repo, "gone", "changed\n");
    };
    refused(
        encoded,
        &[WORKTREE, BOTH],
        &["f"],
        unsupported("working-tree-encoding"),
    );
    same(encoded, &[WORKTREE, BOTH], &["gone"]);
    // git writes the link as a file, without converting it.
    let link = |repo: &Repo| {
        let entries = [
            (File, ".gitattributes", "* text eol=crlf\n"),
            (EntryKind::Symlink, "link", "a\nb"),
        ];
        let tree = git::tree(&repo.path, &entries);
        let commit = git::commit_tree(&repo.path, &tree, &[], "commit");
        repo.git(&["update-ref", "refs/heads/main", &commit]);
        repo.git(&["config", "core.symlinks", "false"]);
        repo.git(&["read-tree", "HEAD"]);
    };
    refused(link, &[WORKTREE, BOTH], &["link"], |err| {
        matches!(err, Error::Unsupported(_))
    });
}

#[test]
fn a_missing_attribute_file_is_read_from_the_index() {
    let missing = |repo: &Repo| {
        attributed(repo);
        repo.git(&["config", "core.eol", "crlf"]);
        remove(repo, ".gitattributes");
        write(repo, "l", "changed\n");
    };
    same(missing, WAYS_FROM_HEAD, &["l"]);
    same(missing, WAYS_FROM_HEAD, &["."]);
    // git does not look into the index then.
    let directory = |repo: &Repo| {
        missing(repo);
        std::fs::create_dir(repo.path.join(".gitattributes")).expect("create a directory");
        repo.git(&["config", "core.autocrlf", "true"]);
    };
    same(directory, WAYS_FROM_HEAD, &["l"]);
    let conflict = |repo: &Repo| {
        missing(repo);
        let mut info = format!(
            "0 {} 0\t.gitattributes\n",
            "0".repeat(repo.id("HEAD").len())
        );
        for (stage, eol) in [(1, "lf"), (2, "crlf"), (3, "lf")] {
            let content = format!("* text eol={eol}\n");
            let id = git::blob(&repo.path, content.as_bytes());
            info.push_str(&format!("100644 {id} {stage}\t.gitattributes\n"));
        }
        repo.git(&["config", "--unset", "core.eol"]);
        git::run_with(
            &repo.path,
            &["update-index", "--index-info"],
            info.as_bytes(),
            &[],
        );
    };
    same(conflict, WAYS_FROM_HEAD, &["l"]);
}

#[test]
fn an_executable_attribute_file_applies() {
    let executable = |repo: &Repo| {
        attributed(repo);
        write(repo, ".gitattributes", "* text eol=crlf\n");
        repo.git(&["add", ".gitattributes"]);
        repo.git(&["update-index", "--chmod=+x", ".gitattributes"]);
        repo.git(&["config", "core.fileMode", "false"]);
        repo.git(&["commit", "--quiet", "-m", "executable"]);
        remove(repo, ".gitattributes");
        write(repo, "l", "changed\n");
    };
    same(executable, WAYS_FROM_HEAD, &["l"]);
}

/// The source has other attributes than the index.
fn other_attributes(repo: &Repo) {
    attributed(repo);
    write(repo, ".gitattributes", "* text eol=crlf\n");
    commit_all(repo);
    write(repo, "l", "changed\n");
}

#[test]
fn files_get_the_line_endings_of_the_attributes_that_are_restored() {
    same(other_attributes, &[from("v1"), both_from("v1")], &["."]);
    same(other_attributes, &[from("v1"), both_from("v1")], &["l"]);
    let staged = |repo: &Repo| {
        other_attributes(repo);
        write(repo, ".gitattributes", "* text eol=lf\n");
        repo.git(&["add", ".gitattributes"]);
    };
    same(staged, WAYS_FROM_HEAD, &["."]);
}

/// git reads the attributes before `#x`, which comes first, and uses them for all files.
#[test]
fn the_order_of_files_does_not_change_their_line_endings() {
    let setup = |repo: &Repo| {
        write(repo, "#x", "x\n");
        attributed(repo);
        write(repo, ".gitattributes", "* text eol=crlf\n");
        write(repo, "#x", "changed\n");
        write(repo, "l", "changed\n");
    };
    let (_dir, repo, out) = theirs(setup, WORKTREE, &["."]);
    assert!(out.status.success());
    assert_eq!(read(&repo, "l"), "l\r\n");
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, setup);
    own(&repo, WORKTREE, &["."], |restore| restore).expect("restored");
    assert_eq!(read(&repo, "l"), "l\n");
    assert_eq!(read(&repo, "#x"), "x\n");
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
}

/// git still has the attributes in the index while it writes the files.
#[test]
fn attributes_that_are_removed_do_not_apply() {
    let setup = |repo: &Repo| {
        write(repo, "l", "l\n");
        commit_all(repo);
        repo.git(&["tag", "v1"]);
        write(repo, ".gitattributes", "* text eol=crlf\n");
        commit_all(repo);
        settle(repo, 1_600_000_000);
        write(repo, "l", "changed\n");
    };
    let (_dir, repo, out) = theirs(setup, both_from("v1"), &["."]);
    assert!(out.status.success());
    assert_eq!(read(&repo, "l"), "l\r\n");
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, setup);
    own(&repo, both_from("v1"), &["."], |restore| restore).expect("restored");
    assert_eq!(read(&repo, "l"), "l\n");
    assert!(!repo.path.join(".gitattributes").exists());
    assert_eq!(repo.git(&["diff", "--name-only"]), "");
    // The index keeps it, and git reads it from there.
    same(setup, &[from("v1")], &["."]);
}

#[test]
fn the_global_attribute_file_is_not_changed() {
    let setup = |repo: &Repo| {
        write(repo, "attributes", "* -text\n");
        base(repo);
        repo.git(&["config", "core.attributesFile", "attributes"]);
        write(repo, "attributes", "* text\n");
        write(repo, "f", "changed\n");
    };
    refused(
        setup,
        &[WORKTREE, BOTH],
        &["."],
        unsupported("global attribute file"),
    );
    same(setup, &[WORKTREE, BOTH], &["f"]);
    let (_dir, repo, out) = theirs(setup, WORKTREE, &["."]);
    assert!(out.status.success());
    assert_eq!(read(&repo, "attributes"), "* -text\n");
}

#[cfg(unix)]
#[test]
fn a_file_that_info_attributes_leads_to_is_not_changed() {
    let setup = |repo: &Repo| {
        write(repo, "attributes", "* -text\n");
        base(repo);
        std::fs::create_dir_all(repo.path.join(".git/info")).expect("create a directory");
        std::os::unix::fs::symlink("../../attributes", repo.path.join(".git/info/attributes"))
            .expect("create a symbolic link");
        write(repo, "attributes", "* text\n");
        write(repo, "f", "changed\n");
    };
    refused(
        setup,
        &[WORKTREE, BOTH],
        &["."],
        unsupported("info/attributes"),
    );
    same(setup, &[WORKTREE, BOTH], &["f"]);
}

// Filter drivers.

fn filter_program() -> String {
    git::shell_path(Path::new(env!("CARGO_BIN_EXE_gitperoxide-filter")))
}

fn filtered(repo: &Repo, driver: &str) {
    base(repo);
    write(repo, ".gitattributes", "f filter=x\n");
    commit_all(repo);
    settle(repo, 1_600_000_100);
    let [first, second] = if driver == "process" {
        ["process", ""]
    } else {
        ["smudge", "clean"]
    };
    let command = |name: &str| match driver {
        "process" => format!("'{}' process", filter_program()),
        _ => format!("'{}' single {name} %f", filter_program()),
    };
    for name in [first, second].into_iter().filter(|name| !name.is_empty()) {
        repo.git(&["config", &format!("filter.x.{name}"), &command(name)]);
    }
    write(repo, "f", "changed\n");
}

#[test]
fn filter_drivers_run_only_where_allowed() {
    for driver in ["single", "process"] {
        let setup = |repo: &Repo| filtered(repo, driver);
        refused(setup, WAYS, &["f"], unsupported("filter"));
        for &way in WAYS {
            let (_dir, theirs, out) = theirs(setup, way, &["f"]);
            assert!(out.status.success());
            let dir = tempfile::tempdir().expect("create temporary directory");
            let ours = init(dir.path(), "own", Format::Sha1, setup);
            own(&ours, way, &["f"], |restore| restore.run_filters(true)).expect("restored");
            assert_eq!(state(&ours), state(&theirs), "{driver} {way:?}");
            assert!(read(&ours, "f").starts_with("smudged\n"));
        }
        // It does not apply to this file.
        same(setup, WAYS, &["dir"]);
    }
}

/// A process gets a ref only for the default source, and none for the index.
#[test]
fn a_filter_process_is_told_the_source() {
    for detached in [false, true] {
        for way in [WORKTREE, BOTH, from("v1"), both_from("HEAD^{tree}")] {
            let dir = tempfile::tempdir().expect("create temporary directory");
            let logs = ["git", "own"].map(|name| {
                let repo = init(&dir.path().join(name), "repo", Format::Sha1, |repo| {
                    filtered(repo, "process");
                });
                if detached {
                    let id = repo.id("HEAD");
                    repo.git(&["update-ref", "--no-deref", "HEAD", &id]);
                    std::fs::write(repo.git_dir.join("HEAD"), format!("{id}\n")).expect("detach");
                }
                let log: PathBuf = dir.path().join(name).join("log");
                let command = format!(
                    "'{}' process --log '{}'",
                    filter_program(),
                    git::shell_path(&log)
                );
                repo.git(&["config", "filter.x.process", &command]);
                if name == "git" {
                    let out = git_restore(&repo, way, &["f"]);
                    assert!(out.status.success(), "{out:?}");
                } else {
                    own(&repo, way, &["f"], |restore| restore.run_filters(true)).expect("restored");
                }
                let log = std::fs::read_to_string(log).expect("a log");
                log.lines()
                    .filter(|line| line.contains("smudge"))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            });
            assert!(!logs[0].is_empty());
            assert_eq!(logs[0], logs[1], "{way:?} {detached}");
        }
    }
}

/// A file whose metadata does not tell whether it changed, and that is not compared, as that takes
/// the driver.
#[test]
fn a_racy_file_with_a_driver_is_written() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, |repo| {
        filtered(repo, "single");
        repo.git(&["config", "core.trustctime", "false"]);
        // It has the content of the blob, as if the driver had not run.
        write(repo, "f", "2\n");
        for file in [repo.path.join("f"), repo.git_dir.join("index")] {
            set_modified(&file, 1_600_000_100);
        }
    });
    own(&repo, WORKTREE, &["f"], |restore| restore.run_filters(true)).expect("restored");
    assert_eq!(read(&repo, "f"), "smudged\n2\n");
}

/// The configuration of Git LFS is compared with the one of `HEAD`.
#[test]
fn a_restored_lfs_configuration_is_refused_only_if_it_changes() {
    let setup = |repo: &Repo| {
        write(repo, ".gitattributes", "f filter=lfs\n");
        write(repo, ".lfsconfig", "[lfs]\n\turl = https://example.com/1\n");
        write(repo, "f", "1\n");
        commit_all(repo);
        repo.git(&["tag", "v1"]);
        write(repo, ".lfsconfig", "[lfs]\n\turl = https://example.com/2\n");
        commit_all(repo);
        for name in ["smudge", "clean"] {
            let command = format!("'{}' single {name} %f", filter_program());
            repo.git(&["config", &format!("filter.lfs.{name}"), &command]);
        }
        repo.git(&["rm", "--quiet", "--cached", ".lfsconfig"]);
        remove(repo, ".lfsconfig");
        write(repo, "f", "changed\n");
    };
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, setup);
    let err = own(&repo, from("v1"), &["."], |restore| {
        restore.run_filters(true)
    });
    assert!(
        matches!(&err, Err(Error::Unsupported(what)) if what.contains(".lfsconfig")),
        "{err:?}"
    );
    own(&repo, BOTH, &["."], |restore| restore.run_filters(true)).expect("restored");
    assert!(read(&repo, ".lfsconfig").contains("example.com/2"));
}

#[test]
fn a_failing_driver_changes_nothing() {
    let setup = |repo: &Repo| {
        filtered(repo, "single");
        let command = format!("'{}' single smudge --fail f %f", filter_program());
        repo.git(&["config", "filter.x.smudge", &command]);
        repo.git(&["config", "filter.x.required", "true"]);
        write(repo, "dir/a", "changed\n");
    };
    refused_with(
        setup,
        WAYS,
        &["f", "dir"],
        |restore| restore.run_filters(true),
        |err| matches!(err, Error::Filter { path, .. } if path == "f"),
    );
}

#[test]
fn an_attribute_file_that_a_driver_converts_is_refused() {
    let setup = |repo: &Repo| {
        filtered(repo, "single");
        write(repo, ".gitattributes", "* filter=x\n");
        commit_all(repo);
        write(repo, ".gitattributes", "# changed\n* filter=x\n");
    };
    refused_with(
        setup,
        &[WORKTREE],
        &[".gitattributes"],
        |restore| restore.run_filters(true),
        unsupported(".gitattributes"),
    );
    // git reads the attributes from the file as it was converted.
    let (_dir, repo, out) = theirs(setup, WORKTREE, &[".gitattributes"]);
    assert!(out.status.success());
    assert_eq!(read(&repo, ".gitattributes"), "smudged\n* filter=x\n");
}

// Names.

/// An index with `Foo` and `foo`, whose files are one where case is ignored, does not keep others
/// from being restored.
#[test]
fn names_that_are_not_selected_do_not_matter() {
    let setup = |repo: &Repo| {
        let entries = [
            (File, "Foo", "1\n"),
            (File, "foo", "2\n"),
            (File, ".GITATTRIBUTES.d/x", "x\n"),
            (File, "sub/.GitAttributes", "* text\n"),
            (File, "f", "f\n"),
        ];
        let tree = git::tree(&repo.path, &entries);
        let commit = git::commit_tree(&repo.path, &tree, &[], "commit");
        repo.git(&["update-ref", "refs/heads/main", &commit]);
        repo.git(&["config", "core.ignoreCase", "true"]);
        repo.git(&["read-tree", "HEAD"]);
        write(repo, "f", "changed\n");
    };
    same(setup, WAYS_FROM_HEAD, &["f"]);
    refused(setup, WAYS_FROM_HEAD, &["foo"], unsupported("same path"));
    refused(
        setup,
        WAYS_FROM_HEAD,
        &["sub"],
        unsupported(".gitattributes"),
    );
}

#[test]
fn a_name_that_differs_in_case_is_restored() {
    let setup = |repo: &Repo| {
        write(repo, "Foo", "1\n");
        commit_all(repo);
        repo.git(&["tag", "v1"]);
        repo.git(&["config", "core.ignoreCase", "true"]);
        repo.git(&["mv", "Foo", "other"]);
        repo.git(&["mv", "other", "foo"]);
        repo.git(&["commit", "--quiet", "-m", "renamed"]);
    };
    // Where case is ignored, git writes `Foo` and then removes `foo`, which is the same file.
    let (_dir, repo, out) = theirs(setup, both_from("v1"), &["Foo", "foo"]);
    assert!(out.status.success());
    assert_eq!(repo.path.join("Foo").exists(), !ignores_case(&repo.path));
    for patterns in [&["Foo", "foo"][..], &["."]] {
        for (way, entry) in [(from("v1"), "foo"), (both_from("v1"), "Foo")] {
            let dir = tempfile::tempdir().expect("create temporary directory");
            let repo = init(dir.path(), "own", Format::Sha1, setup);
            own(&repo, way, patterns, |restore| restore).expect("restored");
            assert_eq!(read(&repo, "Foo"), "1\n");
            assert_eq!(repo.git(&["ls-files"]), entry);
        }
    }
    // git looks for no other path once this pattern matched one, and keeps `foo`.
    let (_dir, repo, out) = theirs(setup, both_from("v1"), &[":(icase)foo"]);
    assert!(out.status.success());
    assert_eq!(repo.git(&["ls-files"]), "Foo\nfoo");
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, setup);
    own(&repo, both_from("v1"), &[":(icase)foo"], |restore| restore).expect("restored");
    assert_eq!(repo.git(&["ls-files"]), "Foo");
    assert_eq!(read(&repo, "Foo"), "1\n");
    refused(
        setup,
        &[from("v1"), both_from("v1")],
        &["Foo"],
        unsupported("same path"),
    );
}

fn ignores_case(dir: &Path) -> bool {
    std::fs::write(dir.join("PROBE"), "").expect("write a file");
    let found = dir.join("probe").exists();
    std::fs::remove_file(dir.join("PROBE")).expect("remove a file");
    found
}

/// Whatever `core.ignoreCase` and `core.precomposeUnicode` say. git loses the other file.
#[test]
fn a_file_with_another_name_is_not_lost() {
    let names = [
        ("core.ignoreCase", "Foo", "foo"),
        ("core.ignoreCase", "sx", "\u{17f}x"),
        ("core.ignoreCase", "\u{df}x", "\u{1e9e}x"),
        ("core.ignoreCase", "\u{3b1}\u{3c3}", "\u{3b1}\u{3c2}"),
        ("core.precomposeUnicode", "caf\u{e9}", "cafe\u{301}"),
    ];
    for (setting, tracked, staged) in names {
        let setup = |repo: &Repo| {
            repo.git(&["config", setting, "false"]);
            write(repo, tracked, "1\n");
            commit_all(repo);
            let id = git::blob(&repo.path, b"2\n");
            let info = format!("100644 {id} 0\t{staged}\n");
            git::run_with(
                &repo.path,
                &["update-index", "--index-info"],
                info.as_bytes(),
                &[],
            );
            write(repo, tracked, "changed\n");
        };
        let (_dir, repo, out) = theirs(setup, BOTH, &[staged]);
        assert!(out.status.success());
        if repo.path.join(tracked).exists() {
            // The filesystem tells the names apart.
            same(setup, &[WORKTREE, BOTH], &[staged]);
        } else {
            refused(
                setup,
                &[WORKTREE, BOTH],
                &[staged],
                unsupported("whose file is the one of"),
            );
        }
    }
}

#[test]
fn a_directory_in_another_case_is_refused() {
    let setup = |repo: &Repo| {
        write(repo, "Dir/x", "x\n");
        commit_all(repo);
        repo.git(&["tag", "v1"]);
        repo.git(&["config", "core.ignoreCase", "true"]);
        repo.git(&["rm", "--quiet", "--cached", "Dir/x"]);
        write(repo, "keep", "k\n");
        repo.git(&["add", "keep"]);
        remove(repo, "Dir");
        write(repo, "dir/y", "untracked\n");
    };
    let dir = tempfile::tempdir().expect("create temporary directory");
    if ignores_case(dir.path()) {
        refused(
            setup,
            &[from("v1")],
            &["Dir"],
            unsupported("in another case"),
        );
    } else {
        same(setup, &[from("v1")], &["Dir"]);
    }
    // One is a file, and the other a directory.
    let setup = |repo: &Repo| {
        let entries = [(File, "foo/bar", "1\n"), (File, "Foo", "2\n")];
        for (entry, name) in entries.iter().zip(["v1", "main"]) {
            let tree = git::tree(&repo.path, &[*entry]);
            let commit = git::commit_tree(&repo.path, &tree, &[], name);
            repo.git(&["update-ref", &format!("refs/heads/{name}"), &commit]);
        }
        // Otherwise, the names are refused as those of one file.
        repo.git(&["config", "core.ignoreCase", "false"]);
        repo.git(&["read-tree", "HEAD"]);
    };
    refused(
        setup,
        &[from("v1")],
        &["foo/bar"],
        unsupported("another name"),
    );
}

// Settings, hooks and failures.

fn hook(repo: &Repo, name: &str) {
    let path = repo.git_dir.join("hooks").join(name);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("create hooks");
    std::fs::write(&path, "#!/bin/sh\n").expect("write a hook");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).expect("chmod");
    }
}

#[test]
fn hooks_are_refused_where_git_runs_them() {
    for (name, ways) in [
        ("post-checkout", WAYS),
        ("post-index-change", &[WORKTREE, BOTH, both_from("v1")]),
    ] {
        let setup = |repo: &Repo| {
            dirty(repo);
            hook(repo, name);
        };
        refused(setup, ways, &["f"], unsupported(name));
        for &way in ways {
            let dir = tempfile::tempdir().expect("create temporary directory");
            let repo = init(dir.path(), "own", Format::Sha1, setup);
            own(&repo, way, &["f"], |restore| restore.skip_hooks(true)).expect("restored");
            assert_ne!(read(&repo, "f"), "changed\n");
        }
    }
    let other = |repo: &Repo| {
        dirty(repo);
        hook(repo, "reference-transaction");
    };
    same(other, WAYS, &["f"]);
    let unused = |repo: &Repo| {
        dirty(repo);
        hook(repo, "post-index-change");
    };
    same(unused, &[from("v1")], &["f"]);
}

/// The operation goes on, and `HEAD` and its branch stay.
#[test]
fn a_merge_in_progress_stays() {
    let merging = |repo: &Repo| {
        dirty(repo);
        let id = repo.id("v1^{commit}");
        std::fs::write(repo.git_dir.join("MERGE_HEAD"), format!("{id}\n")).expect("MERGE_HEAD");
        std::fs::write(repo.git_dir.join("MERGE_MSG"), "message\n").expect("MERGE_MSG");
    };
    same(merging, WAYS, &["f"]);
}

/// An index that was made to lead out of the worktree. git writes and removes such files.
#[test]
fn names_that_lead_out_of_the_worktree_are_refused() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let victim = dir.path().join("victim");
    let absolute = git::shell_path(&victim);
    for (number, name) in ["../victim", &absolute, "a/../../victim", ".git/victim"]
        .into_iter()
        .enumerate()
    {
        let repo = init(dir.path(), &format!("repo{number}"), Format::Sha1, base);
        std::fs::write(&victim, "mine\n").expect("write a file");
        std::fs::write(repo.git_dir.join("victim"), "mine\n").expect("write a file");
        let mut index = driver::open(&repo.path).open_index().expect("an index");
        let blob = index.entries()[0].id;
        index.dangerously_push_entry(
            Default::default(),
            blob,
            gix::index::entry::Flags::empty(),
            gix::index::entry::Mode::FILE,
            name.into(),
        );
        index.sort_entries();
        index
            .write(Default::default(), Default::default(), None)
            .expect("write the index");
        for way in [WORKTREE, BOTH, from("v1"), both_from("v1")] {
            let result = own(&repo, way, &["."], |restore| restore);
            assert!(
                matches!(result, Err(Error::InvalidPath(_))),
                "{name}: {result:?}"
            );
        }
        for file in [&victim, &repo.git_dir.join("victim")] {
            assert_eq!(std::fs::read(file).expect("a file"), b"mine\n", "{name}");
        }
    }
}

#[test]
fn a_locked_index_is_refused() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, dirty);
    std::fs::write(repo.git_dir.join("index.lock"), "").expect("lock the index");
    for &way in WAYS {
        let result = own(&repo, way, &["f"], |restore| restore);
        assert!(matches!(result, Err(Error::Locked)), "{result:?}");
    }
    assert_eq!(read(&repo, "f"), "changed\n");
}

#[test]
fn an_interrupted_restore_changes_nothing() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, dirty);
    let before = state(&repo);
    let result = checkout::restore(&driver::open(&repo.path), ["."])
        .execute(&mut gix::progress::Discard, &AtomicBool::new(true));
    assert!(matches!(result, Err(Error::Interrupted)), "{result:?}");
    assert_eq!(state(&repo), before);
}

#[test]
fn a_bare_repository_has_nothing_to_restore() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = Repo::init(&dir.path().join("bare"), Format::Sha1, true);
    repo.commit("refs/heads/main", "c1");
    let result = own(&repo, BOTH, &["."], |restore| restore);
    assert!(matches!(result, Err(Error::NoWorktree)), "{result:?}");
}

/// What can be written is, and the index stays, so that the same restore goes on from there.
#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_written_leaves_the_index() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = init(dir.path(), "own", Format::Sha1, dirty);
    let locked = repo.path.join("dir");
    std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o555)).expect("chmod");
    let writable = std::fs::write(locked.join("probe"), "").is_ok();
    let before = std::fs::read(repo.git_dir.join("index")).expect("an index");
    let result = own(&repo, BOTH, &["f", "dir/a"], |restore| restore);
    std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o755)).expect("chmod");
    // The superuser may write anywhere.
    if writable {
        return;
    }
    assert!(matches!(&result, Err(Error::Write { failed, .. }) if failed[0].path == "dir/a"));
    assert_eq!(read(&repo, "f"), "2\n");
    assert_eq!(
        std::fs::read(repo.git_dir.join("index")).expect("an index"),
        before
    );
    own(&repo, BOTH, &["f", "dir/a"], |restore| restore).expect("restored");
    assert_eq!(read(&repo, "dir/a"), "a2\n");
    // git writes the index all the same.
    let repo = init(dir.path(), "git", Format::Sha1, dirty);
    let locked = repo.path.join("dir");
    let before = repo.git(&["ls-files", "--stage"]);
    std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o555)).expect("chmod");
    let out = git_restore(&repo, BOTH, &["f", "dir/a"]);
    std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o755)).expect("chmod");
    assert!(!out.status.success());
    assert_ne!(repo.git(&["ls-files", "--stage"]), before);
}

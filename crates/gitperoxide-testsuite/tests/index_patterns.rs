//! Updates of the index by pattern: `git add --all` and `git add --update`.
//!
//! Scenarios in which both do the same run with the git CLI and with gitperoxide, each in a
//! repository made the same way, and compare what they leave. The others check what gitperoxide
//! does, or that it left the index file as it was.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use gitperoxide::index::{self, Error, Outcome};
use gitperoxide_testsuite::driver;
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::snapshot::Snapshot;

/// An update.
#[derive(Debug, Clone, Copy)]
struct Op<'a> {
    patterns: &'a [&'a str],
    untracked: bool,
    ignored: bool,
    repositories: bool,
}

/// `git add --all -- <patterns>`
fn all<'a>(patterns: &'a [&'a str]) -> Op<'a> {
    Op {
        patterns,
        untracked: true,
        ignored: false,
        repositories: false,
    }
}

/// `git add --update -- <patterns>`
fn tracked<'a>(patterns: &'a [&'a str]) -> Op<'a> {
    Op {
        untracked: false,
        ..all(patterns)
    }
}

impl Op<'_> {
    fn ignored(self) -> Self {
        Op {
            ignored: true,
            ..self
        }
    }

    fn repositories(self) -> Self {
        Op {
            repositories: true,
            ..self
        }
    }
}

type Config<'a> = &'a [(&'a str, &'a str)];
const NONE: Config<'static> = &[];
const IGNORE_CASE: Config<'static> = &[("core.ignoreCase", "true")];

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

/// Write files that have their path as content.
fn files(repo: &Path, paths: &[&str]) {
    for path in paths {
        write(repo, path, &format!("{path}\n"));
    }
}

fn remove(repo: &Path, path: &str) {
    let path = repo.join(path);
    let metadata = std::fs::symlink_metadata(&path).expect("something to remove");
    if metadata.is_dir() {
        std::fs::remove_dir_all(path).expect("remove a directory");
    } else {
        std::fs::remove_file(path).expect("remove a file");
    }
}

fn commit_all(repo: &Path) {
    git::run(repo, &["add", "-A", "-f"]);
    git::run(
        repo,
        &["commit", "--quiet", "--allow-empty", "-m", "commit"],
    );
}

/// Make a repository with a commit at `path` in the worktree of `repo`.
fn nested(repo: &Path, path: &str) {
    let format = git::run(repo, &["rev-parse", "--show-object-format"]);
    let format = if format == "sha1" {
        Format::Sha1
    } else {
        Format::Sha256
    };
    let nested = repo.join(path);
    git::init(&nested, format, false);
    files(&nested, &["x"]);
    commit_all(&nested);
}

fn advance(repo: &Path, path: &str) {
    git::run(
        &repo.join(path),
        &["commit", "--quiet", "--allow-empty", "-m", "another"],
    );
}

/// Put entries into the index that are `<mode> <id> <stage>\t<path>`, where the id is that of a
/// blob with the content of `HEAD`'s first file unless it is given.
fn stage(repo: &Path, path: &str, stages: &[(u32, &str, &str)]) {
    let mut info = String::new();
    for (stage, mode, content) in stages {
        let id = if *mode == "160000" {
            (*content).to_owned()
        } else {
            git::blob(repo, content.as_bytes())
        };
        info.push_str(&format!("{mode} {id} {stage}\t{path}\n"));
    }
    git::run_with(
        repo,
        &["update-index", "--index-info"],
        info.as_bytes(),
        &[],
    );
}

#[cfg(unix)]
fn link(repo: &Path, target: &str, path: &str) {
    std::os::unix::fs::symlink(target, repo.join(path)).expect("create a symbolic link");
}

#[cfg(unix)]
fn fifo(repo: &Path, path: &str) {
    let made = std::process::Command::new("mkfifo")
        .arg(repo.join(path))
        .status()
        .expect("run mkfifo");
    assert!(made.success());
}

#[cfg(unix)]
fn set_mode(repo: &Path, path: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(repo.join(path), PermissionsExt::from_mode(mode))
        .expect("set permissions");
}

fn run_git(repo: &Path, op: Op<'_>) {
    let mut args = vec!["add", if op.untracked { "-A" } else { "-u" }];
    if op.ignored {
        args.push("-f");
    }
    args.push("--");
    args.extend(op.patterns);
    git::run(repo, &args);
}

fn run_ours(repo: &Path, op: Op<'_>) -> Result<Outcome, Error> {
    let repo = driver::open(repo);
    let update = index::update(&repo)
        .add_ignored(op.ignored)
        .add_repositories(op.repositories);
    let patterns = op.patterns.iter().copied();
    if op.untracked {
        update.add_all(patterns)
    } else {
        update.update_tracked(patterns)
    }
    .execute(
        &mut gitperoxide::gix::progress::Discard,
        &AtomicBool::new(false),
    )
}

#[track_caller]
fn same_in(format: Format, config: Config<'_>, setup: impl Fn(&Path), op: Op<'_>) {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let theirs = repository(dir.path(), "theirs", format, config);
    let ours = repository(dir.path(), "ours", format, config);
    setup(&theirs);
    setup(&ours);
    run_git(&theirs, op);
    run_ours(&ours, op).unwrap_or_else(|err| panic!("{op:?}: {err}: {err:?}"));
    assert_eq!(Snapshot::take(&ours), Snapshot::take(&theirs), "{op:?}");
}

/// Compare what git and gitperoxide leave after `op`, in repositories made by `setup`.
#[track_caller]
fn same(config: Config<'_>, setup: impl Fn(&Path), op: Op<'_>) {
    same_in(Format::Sha1, config, setup, op);
}

/// [`same`] for updates with and without untracked files, and both object formats.
#[track_caller]
fn same_both(config: Config<'_>, setup: impl Fn(&Path), patterns: &[&str]) {
    for format in Format::ALL {
        same_in(format, config, &setup, all(patterns).repositories());
        same_in(format, config, &setup, tracked(patterns).repositories());
    }
}

/// The paths in the index after `op`, in a repository made by `setup`.
#[track_caller]
fn listed(config: Config<'_>, setup: impl Fn(&Path), op: Op<'_>) -> String {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, config);
    setup(&repo);
    run_ours(&repo, op).unwrap_or_else(|err| panic!("{op:?}: {err}: {err:?}"));
    git::run(&repo, &["-c", "core.quotePath=false", "ls-files"]).replace('\n', " ")
}

/// Check that `op` fails with an error that `matches`, and leaves the index file as it was.
#[track_caller]
fn refused(
    config: Config<'_>,
    setup: impl Fn(&Path),
    op: Op<'_>,
    matches: impl Fn(&Error) -> bool,
) {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, config);
    setup(&repo);
    let index = repo.join(".git/index");
    let before = std::fs::read(&index).ok();
    let err = run_ours(&repo, op).expect_err("a failure");
    assert!(matches(&err), "{op:?}: {err}: {err:?}");
    assert_eq!(std::fs::read(&index).ok(), before);
    assert!(!repo.join(".git/index.lock").exists());
}

fn unsupported(err: &Error) -> bool {
    matches!(err, Error::Unsupported(_))
}

fn beyond(err: &Error) -> bool {
    matches!(err, Error::Beyond { .. })
}

fn unreadable(err: &Error) -> bool {
    matches!(err, Error::Worktree { .. })
}

fn unmatched(pattern: &str) -> impl Fn(&Error) -> bool {
    move |err| matches!(err, Error::Unmatched(given) if given == pattern)
}

fn ignored(paths: &[&str]) -> impl Fn(&Error) -> bool {
    move |err| matches!(err, Error::Ignored(given) if given == paths)
}

/// Tracked files that were changed and deleted, and new ones.
fn changes(repo: &Path) {
    files(repo, &["changed", "gone", "kept", "d/changed", "d/gone"]);
    files(repo, &["e/only"]);
    commit_all(repo);
    write(repo, "changed", "another content\n");
    write(repo, "d/changed", "another content\n");
    for path in ["gone", "d/gone", "e"] {
        remove(repo, path);
    }
    files(repo, &["new", "d/new", "d-new", "f/g/new"]);
}

#[test]
fn the_index_follows_the_worktree() {
    same_both(NONE, changes, &[]);
    for patterns in [
        &["."][..],
        &["d"],
        &["d/"],
        &["d/", "new"],
        &["*n*w"],
        &["d/*", ":!d/new"],
        &[":!d"],
        &[":/", ":^*new"],
        &["*.nothing", "."],
    ] {
        if patterns != ["*.nothing", "."] {
            same(NONE, changes, all(patterns));
        } else {
            refused(NONE, changes, all(patterns), unmatched("*.nothing"));
        }
    }
    for patterns in [
        &["d"][..],
        &["gone", "changed"],
        &["*e*"],
        &["e"],
        &["e/"],
        &[":!d"],
        &[":(glob)*"],
        &[":(icase)GONE"],
    ] {
        same(NONE, changes, tracked(patterns));
    }
    let nothing = |repo: &Path| {
        files(repo, &["a"]);
        commit_all(repo);
    };
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    nothing(&repo);
    assert!(!run_ours(&repo, all(&[])).expect("nothing to do").changed);
}

#[test]
fn patterns_have_to_match_something() {
    for (op, pattern) in [
        (all(&["new", "nowhere"]), "nowhere"),
        (all(&["n*z"]), "n*z"),
        (all(&["new/"]), "new/"),
        (tracked(&["new"]), "new"),
        (tracked(&["f"]), "f"),
        (tracked(&["changed", "new"]), "new"),
    ] {
        refused(NONE, changes, op, unmatched(pattern));
    }
    let empty = |repo: &Path| {
        files(repo, &["a"]);
        std::fs::create_dir(repo.join("empty")).expect("create a directory");
    };
    for patterns in [&["empty"][..], &["empty/"], &["."], &[]] {
        same(NONE, empty, all(patterns));
    }
    // What is excluded has matched before.
    assert_eq!(listed(NONE, empty, all(&["a", ":!a"])), "");
    assert_eq!(listed(NONE, |_| {}, tracked(&["."])), "");
    refused(NONE, empty, all(&["../a"]), |err| {
        matches!(err, Error::InvalidPattern { .. })
    });
    refused(NONE, empty, all(&["/"]), |err| {
        matches!(err, Error::InvalidPattern { .. })
    });
    refused(NONE, empty, all(&[":(attr:x)a"]), unsupported);
}

#[test]
fn files_and_directories_replace_each_other() {
    let setup = |repo: &Path| {
        files(repo, &["d/x", "d/y/z", "f", "g"]);
        commit_all(repo);
        remove(repo, "d");
        remove(repo, "f");
        remove(repo, "g");
        files(repo, &["d", "f/x"]);
        std::fs::create_dir(repo.join("g")).expect("create a directory");
    };
    same_both(NONE, setup, &[]);
    same(NONE, setup, all(&["d"]));
    same(NONE, setup, all(&["f"]));
    same(NONE, setup, tracked(&["f"]));
}

#[cfg(unix)]
#[test]
fn links_replace_files_and_directories() {
    let setup = |repo: &Path| {
        files(repo, &["d/x", "e/x", "f", "script"]);
        link(repo, "f", "to-file");
        commit_all(repo);
        remove(repo, "d");
        remove(repo, "f");
        remove(repo, "to-file");
        link(repo, "e", "d");
        link(repo, "f", "f");
        files(repo, &["to-file"]);
        link(repo, "nowhere", "new");
        set_mode(repo, "script", 0o755);
    };
    same_both(NONE, setup, &[]);
    for op in [all(&["d/x"]), all(&["d/"]), tracked(&["d/x"])] {
        refused(NONE, setup, op, beyond);
    }
    // Git fails on what is excluded, too.
    assert_eq!(
        listed(NONE, setup, all(&["d", ":!d/x"])),
        "d e/x f script to-file"
    );
}

#[test]
fn conflicts_are_resolved_as_the_worktree_has_them() {
    let conflict = [
        (1, "100644", "base\n"),
        (2, "100755", "ours\n"),
        (3, "100644", "theirs\n"),
    ];
    let setup = |repo: &Path| {
        files(repo, &["other"]);
        commit_all(repo);
        for path in ["both", "gone", "dir"] {
            stage(repo, path, &conflict);
        }
        files(repo, &["both", "dir/new"]);
    };
    same_both(NONE, setup, &[]);
    same(NONE, setup, tracked(&["gone"]));
}

fn ignores(repo: &Path) {
    write(repo, ".gitignore", "*.o\n!kept.o\nout/\n");
    files(repo, &["tracked.o", "out/tracked"]);
    commit_all(repo);
    files(
        repo,
        &["a.o", "a.c", "kept.o", "out/a", "sub/b.o", "sub/b.c"],
    );
    write(repo, "sub/.gitignore", "!b.o\n");
    write(repo, "tracked.o", "changed\n");
    write(repo, "out/tracked", "changed\n");
}

#[test]
fn ignored_files_are_left_alone() {
    same_both(NONE, ignores, &[]);
    for patterns in [
        &["a.*"][..],
        &["tracked.o"],
        &["sub"],
        &["sub", "*.o"],
        &["*", ":!a.c"],
    ] {
        same(NONE, ignores, all(patterns));
    }
    same(NONE, ignores, tracked(&["out"]));
    for patterns in [&["."][..], &["a.o"], &["out"], &["out/a", "a.*"]] {
        same(NONE, ignores, all(patterns).ignored());
    }
    for (patterns, paths) in [
        (&["a.o"][..], &["a.o"][..]),
        (&["a.c", "a.o"], &["a.o"]),
        (&["out/a"], &["out"]),
        (&["out/", "a.o"], &["a.o", "out"]),
    ] {
        refused(NONE, ignores, all(patterns), ignored(paths));
    }
    for (patterns, pattern) in [
        (&["a.c", "out/zzz"][..], "out/zzz"),
        (&["out/n*"], "out/n*"),
        (&["b*.o"], "b*.o"),
    ] {
        refused(NONE, ignores, all(patterns), unmatched(pattern));
    }
    // Git counts what is excluded as named, and fails after adding the rest.
    assert_eq!(
        listed(NONE, ignores, all(&["a.c", ":!a.o", ":!out"])),
        ".gitignore a.c out/tracked tracked.o"
    );
    assert_eq!(
        listed(NONE, ignores, all(&["a.o", "a.c", ":!a.o"])),
        ".gitignore a.c out/tracked tracked.o"
    );
    let below_ignored = |repo: &Path| {
        ignores(repo);
        nested(repo, "out/sub");
        git::run(repo, &["add", "-f", "out/sub"]);
        advance(repo, "out/sub");
        git::run(repo, &["update-index", "--skip-worktree", "out/tracked"]);
    };
    refused(
        NONE,
        below_ignored,
        all(&["out/tracked"]),
        unmatched("out/tracked"),
    );
    assert_eq!(
        listed(NONE, below_ignored, all(&["out/sub/"])),
        ".gitignore out/sub out/tracked tracked.o"
    );
    // A tracked file is not ignored, wherever it is.
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    ignores(&repo);
    assert!(
        run_ours(&repo, all(&["out/tracked"]))
            .expect("updated")
            .changed
    );
    assert_eq!(git::run(&repo, &["diff", "--name-only"]), "tracked.o");
}

#[test]
fn rules_for_ignored_files_come_from_where_git_reads_them() {
    let setup = |repo: &Path| {
        write(repo, "rules", "*.global\n");
        write(repo, ".git/info/exclude", "*.info\n");
        write(repo, "d/.gitignore", "*.skipped\n");
        write(repo, "e/.gitignore", "*.deleted\n");
        commit_all(repo);
        git::run(repo, &["update-index", "--skip-worktree", "d/.gitignore"]);
        remove(repo, "d/.gitignore");
        remove(repo, "e/.gitignore");
        // git reads it whatever the mode of its entry is.
        for (dir, mode) in [("x", "100755"), ("l", "120000")] {
            let path = format!("{dir}/.gitignore");
            let entry = format!("{mode},{},{path}", git::blob(repo, b"*.skipped\n"));
            git::run(repo, &["update-index", "--add", "--cacheinfo", &entry]);
            git::run(repo, &["update-index", "--skip-worktree", &path]);
            files(repo, &[&format!("{dir}/a.skipped")]);
        }
        // git takes a directory in its place for an empty file.
        let entry = format!("100644,{},y/.gitignore", git::blob(repo, b"*.skipped\n"));
        git::run(repo, &["update-index", "--add", "--cacheinfo", &entry]);
        git::run(repo, &["update-index", "--skip-worktree", "y/.gitignore"]);
        files(repo, &["y/a.skipped"]);
        std::fs::create_dir(repo.join("y/.gitignore")).expect("create a directory");
        files(repo, &["a.global", "a.info", "d/a.skipped", "e/a.deleted"]);
        files(repo, &["a.other"]);
    };
    let dir = tempfile::tempdir().expect("create temporary directory");
    let rules = dir.path().join("rules");
    std::fs::write(&rules, "*.global\n").expect("write a file");
    let rules = rules.to_str().expect("a path in UTF-8").replace('\\', "/");
    let config = &[("core.excludesFile", rules.as_str())];
    same(config, setup, all(&[]));
    assert_eq!(
        listed(config, setup, all(&[])),
        "a.other d/.gitignore e/a.deleted l/.gitignore rules x/.gitignore y/.gitignore y/a.skipped"
    );
}

#[test]
fn nested_repositories_are_added_only_if_allowed() {
    let setup = |repo: &Path| {
        files(repo, &["a", "was-file"]);
        commit_all(repo);
        nested(repo, "sub");
        remove(repo, "was-file");
        nested(repo, "was-file");
    };
    same_both(NONE, setup, &[]);
    for patterns in [&["sub"][..], &["sub/"], &["sub/*"], &["s*"]] {
        same(NONE, setup, all(patterns).repositories());
        refused(NONE, setup, all(patterns), unsupported);
    }
    refused(NONE, setup, tracked(&[]), unsupported);
    assert_eq!(
        listed(NONE, setup, all(&[".", ":!sub", ":!was-file"])),
        "a was-file"
    );
    refused(
        NONE,
        setup,
        all(&["sub/x"]).repositories(),
        unmatched("sub/x"),
    );

    let ignored_repository = |repo: &Path| {
        nested(repo, "sub");
        write(repo, ".gitignore", "sub\n");
    };
    same(NONE, ignored_repository, all(&[]));

    let without_commit = |repo: &Path| {
        files(repo, &["a", "sub/x"]);
        git::init(&repo.join("sub"), Format::Sha1, false);
    };
    refused(NONE, without_commit, all(&[]).repositories(), unsupported);
    same(NONE, without_commit, all(&["a"]));
    let other_format = |repo: &Path| {
        git::init(&repo.join("sub"), Format::Sha256, false);
        files(repo, &["sub/x"]);
        commit_all(&repo.join("sub"));
    };
    refused(NONE, other_format, all(&[]).repositories(), unsupported);
    let broken = |repo: &Path| {
        files(repo, &["sub/x"]);
        write(repo, "sub/.git", "gitdir: nowhere\n");
    };
    refused(NONE, broken, all(&[]).repositories(), unsupported);
    let linked = |repo: &Path| {
        files(repo, &["a"]);
        commit_all(repo);
        git::run(repo, &["worktree", "add", "--quiet", "wt"]);
    };
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    linked(&repo);
    run_ours(&repo, all(&[]).repositories()).expect("added");
    let head = git::run(&repo, &["rev-parse", "HEAD"]);
    assert_eq!(
        git::run(&repo, &["ls-files", "-s", "wt"]),
        format!("160000 {head} 0\twt")
    );
}

#[test]
fn files_of_a_nested_repository_may_be_tracked() {
    let setup = |repo: &Path| {
        files(repo, &["sub/x", "sub/y"]);
        commit_all(repo);
        git::init(&repo.join("sub"), Format::Sha1, false);
        write(repo, "sub/x", "changed\n");
        files(repo, &["sub/new"]);
    };
    same_both(NONE, setup, &[]);
    // The last entry goes while others come.
    let replaced = |repo: &Path| {
        setup(repo);
        remove(repo, "sub/x");
        remove(repo, "sub/y");
    };
    same_both(NONE, replaced, &[]);
}

#[test]
fn a_worktree_around_its_git_directory_is_not_nested() {
    for op in [all(&[]), all(&["inner"])] {
        let make = |dir: &Path| {
            let repo = dir.join("inner");
            files(dir, &["a", "inner/b"]);
            git::init(&repo, Format::Sha1, false);
            git::run(&repo, &["config", "core.worktree", "../.."]);
            repo
        };
        let theirs = tempfile::tempdir().expect("create temporary directory");
        let ours = tempfile::tempdir().expect("create temporary directory");
        let patterns: Vec<String> = op.patterns.iter().map(|p| format!(":/{p}")).collect();
        let repo = make(theirs.path());
        let mut args = vec!["add", "-A", "--"];
        if patterns.is_empty() {
            args.push(":/");
        }
        args.extend(patterns.iter().map(String::as_str));
        git::run(&repo, &args);
        let expected = git::run(&repo, &["ls-files", "--full-name", ":/"]);
        let repo = make(ours.path());
        run_ours(&repo, op).expect("added");
        assert_eq!(
            git::run(&repo, &["ls-files", "--full-name", ":/"]),
            expected
        );
    }
}

/// A submodule that has moved, one that has not, and one that is not checked out.
fn submodules(repo: &Path) {
    for path in ["moved", "same", "absent", "gone", "was"] {
        nested(repo, path);
    }
    git::run(repo, &["add", "-A"]);
    git::run(repo, &["commit", "--quiet", "-m", "commit"]);
    advance(repo, "moved");
    write(repo, "same/x", "changed\n");
    remove(repo, "absent/.git");
    remove(repo, "gone");
    remove(repo, "was");
    files(repo, &["was"]);
}

#[test]
fn submodules_follow_their_head() {
    same_both(NONE, submodules, &[]);
    for patterns in [&["moved"][..], &["moved/"], &["same"], &["was"], &["m*"]] {
        same(NONE, submodules, all(patterns));
        same(NONE, submodules, tracked(patterns));
    }
    refused(NONE, submodules, all(&["moved/x"]), beyond);
    refused(NONE, submodules, tracked(&["moved/x"]), beyond);
    let broken = |repo: &Path| {
        submodules(repo);
        remove(repo, "same/.git");
        write(repo, "same/.git", "gitdir: nowhere\n");
    };
    refused(NONE, broken, tracked(&[]), unsupported);
    same(NONE, broken, tracked(&["moved"]));

    // Files that were changed in a submodule do not change the index file.
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    submodules(&repo);
    let outcome = run_ours(&repo, all(&["same"])).expect("nothing to do");
    assert!(!outcome.changed);
}

#[test]
fn a_submodule_is_added_by_its_path() {
    let add = |setup: &dyn Fn(&Path), path: &str, allowed: bool| {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
        setup(&repo);
        index::update(&driver::open(&repo))
            .add(path)
            .add_repositories(allowed)
            .execute(
                &mut gitperoxide::gix::progress::Discard,
                &AtomicBool::new(false),
            )?;
        let head = git::run(&repo.join(path), &["rev-parse", "HEAD"]);
        assert_eq!(
            git::run(&repo, &["ls-files", "-s", path]),
            format!("160000 {head} 0\t{path}")
        );
        Ok(())
    };
    add(&submodules, "moved", false).expect("added");
    add(&|repo| nested(repo, "sub"), "sub", true).expect("added");
    for err in [
        add(&|repo| nested(repo, "sub"), "sub", false),
        add(&submodules, "absent", true),
        add(&|repo| files(repo, &["dir/x"]), "dir", true),
        add(
            &|repo| {
                files(repo, &["sub/x"]);
                commit_all(repo);
                nested(repo, "sub");
            },
            "sub",
            true,
        ),
    ] {
        assert!(unsupported(&err.expect_err("refused")));
    }
}

#[test]
fn submodules_with_ignore_all_have_to_be_named() {
    let setup = |repo: &Path| {
        for path in ["sub", "same"] {
            nested(repo, path);
        }
        write(
            repo,
            ".gitmodules",
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n\tignore = all\n\tignore = no\n\
             [submodule \"same\"]\n\tpath = same\n\turl = ./same\n\tignore = all\n",
        );
        commit_all(repo);
        advance(repo, "sub");
    };
    same_both(NONE, setup, &[]);
    for op in [all(&["sub"]), tracked(&["sub/"])] {
        same(NONE, setup, op.ignored());
        refused(NONE, setup, op, ignored(&["sub"]));
    }
    same(NONE, setup, all(&["same"]));
    // Only naming it adds it, whatever else is added.
    for op in [all(&["s*"]), all(&["s*"]).ignored(), all(&[]).ignored()] {
        same(NONE, setup, op);
    }
    same(NONE, setup, tracked(&["s*"]).ignored());
    let broken = |repo: &Path| {
        setup(repo);
        remove(repo, "sub/.git");
        write(repo, "sub/.git", "gitdir: nowhere\n");
    };
    // Git fails here.
    assert_eq!(listed(NONE, broken, tracked(&[])), ".gitmodules same sub");
    refused(NONE, broken, tracked(&["sub"]), ignored(&["sub"]));
    refused(NONE, broken, tracked(&["sub"]).ignored(), unsupported);
}

#[test]
fn an_unmerged_submodule_is_resolved_with_a_repository_only() {
    let setup = |repo: &Path| {
        files(repo, &["a"]);
        commit_all(repo);
        let ids = ["1", "2", "3"].map(|digit| digit.repeat(40));
        let stages = [
            (1, "160000", ids[0].as_str()),
            (2, "160000", ids[1].as_str()),
            (3, "160000", ids[2].as_str()),
        ];
        stage(repo, "sub", &stages);
    };
    same(
        NONE,
        |repo| {
            setup(repo);
            nested(repo, "sub");
        },
        tracked(&[]),
    );
    same(NONE, setup, tracked(&[]));
    let directory = |repo: &Path| {
        setup(repo);
        std::fs::create_dir(repo.join("sub")).expect("create a directory");
    };
    refused(NONE, directory, tracked(&[]), unsupported);
}

#[test]
fn attributes_that_were_deleted_no_longer_apply() {
    let setup = |repo: &Path| {
        write(repo, "a", "one\n");
        write(repo, "z", "one\n");
        write(repo, "d/z", "one\n");
        write(repo, ".gitattributes", "* text\n");
        commit_all(repo);
        for path in ["a", "z", "d/z"] {
            write(repo, path, "another\r\ncontent\r\n");
        }
        remove(repo, ".gitattributes");
    };
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    setup(&repo);
    run_ours(&repo, all(&[])).expect("added");
    for path in ["a", "z", "d/z"] {
        assert_eq!(
            git::output(&repo, &["cat-file", "blob", &format!(":{path}")]).stdout,
            b"another\r\ncontent\r\n",
            "{path}"
        );
    }
    // The file of the index applies while the removal is not staged.
    same(NONE, setup, all(&["a", "z"]));
}

#[test]
fn marked_entries_are_left_alone() {
    let setup = |repo: &Path| {
        files(repo, &["valid", "valid-gone", "skipped", "s/skipped", "a"]);
        commit_all(repo);
        git::run(
            repo,
            &["update-index", "--assume-unchanged", "valid", "valid-gone"],
        );
        let args = ["update-index", "--skip-worktree", "skipped", "s/skipped"];
        git::run(repo, &args);
        write(repo, "valid", "changed\n");
        write(repo, "a", "changed\n");
        write(repo, "s/skipped", "changed\n");
        remove(repo, "valid-gone");
        remove(repo, "skipped");
    };
    same_both(NONE, setup, &[]);
    same(NONE, setup, all(&["valid"]));
    refused(NONE, setup, all(&["skipped"]), unmatched("skipped"));
    refused(NONE, setup, all(&["s"]), unmatched("s"));
    refused(NONE, setup, tracked(&["s"]), unmatched("s"));

    let intent = |repo: &Path| {
        files(repo, &["a", "gone", "same"]);
        git::run(repo, &["add", "-N", "a", "gone"]);
        remove(repo, "gone");
    };
    same_both(NONE, intent, &[]);
}

/// Whether the filesystem of temporary directories takes names in another case for the same.
fn ignores_case() -> bool {
    let dir = tempfile::tempdir().expect("create temporary directory");
    files(dir.path(), &["file"]);
    dir.path().join("FILE").exists()
}

#[test]
fn case_follows_the_index() {
    let renamed = |repo: &Path| {
        files(repo, &["foo", "Dir/a"]);
        commit_all(repo);
        std::fs::rename(repo.join("foo"), repo.join("FOO")).expect("rename a file");
        write(repo, "FOO", "changed\n");
    };
    let in_other_case = |repo: &Path| {
        files(repo, &["Dir/a"]);
        commit_all(repo);
        std::fs::rename(repo.join("Dir"), repo.join("dir")).expect("rename a directory");
        write(repo, "dir/a", "changed\n");
        files(repo, &["dir/new"]);
    };
    if ignores_case() {
        same(IGNORE_CASE, renamed, all(&[]));
        same(IGNORE_CASE, renamed, all(&["foo"]));
        same(IGNORE_CASE, renamed, tracked(&[":(icase)FOO"]));
        same(IGNORE_CASE, in_other_case, all(&[]));
        // The pattern would add the new file and leave out the change of the tracked one.
        refused(IGNORE_CASE, in_other_case, all(&["d*"]), unsupported);
    } else {
        // Git removes `foo` and does not add `FOO`.
        refused(IGNORE_CASE, renamed, all(&[]), unsupported);
        refused(IGNORE_CASE, renamed, all(&["foo"]), unsupported);
        refused(IGNORE_CASE, in_other_case, all(&[]), unsupported);
        let both = |repo: &Path| {
            files(repo, &["foo"]);
            commit_all(repo);
            files(repo, &["FOO"]);
        };
        refused(IGNORE_CASE, both, all(&[]), unsupported);
    }
    refused(IGNORE_CASE, renamed, all(&["FOO"]), unmatched("FOO"));
    refused(IGNORE_CASE, in_other_case, all(&["dir"]), unmatched("dir"));
    refused(
        IGNORE_CASE,
        in_other_case,
        all(&["dir/*"]),
        unmatched("dir/*"),
    );
    refused(IGNORE_CASE, renamed, tracked(&["FOO"]), unmatched("FOO"));
    let submodule = |repo: &Path| {
        nested(repo, "Sub");
        commit_all(repo);
        advance(repo, "Sub");
        std::fs::rename(repo.join("Sub"), repo.join("sub")).expect("rename a directory");
    };
    refused(IGNORE_CASE, submodule, all(&["sub"]), unmatched("sub"));
    if ignores_case() {
        same(IGNORE_CASE, submodule, all(&[]));
    } else {
        refused(IGNORE_CASE, submodule, all(&[]), unsupported);
    }

    // What excludes does so in any case, unlike in git.
    let setup = |repo: &Path| {
        files(repo, &["Dir/a", "b"]);
    };
    assert_eq!(listed(IGNORE_CASE, setup, all(&[":!dir"])), "b");
    let sensitive = &[("core.ignoreCase", "false")];
    same(sensitive, setup, all(&[":!dir"]));
}

#[cfg(target_os = "macos")]
#[test]
fn names_that_are_not_composed_stay_in_the_index() {
    let decomposed = "e\u{301}";
    let composed = "\u{e9}";
    let new = |repo: &Path| {
        files(repo, &[decomposed, &format!("d{decomposed}/x")]);
        write(repo, ".gitignore", "\u{fc}\n");
        files(repo, &["u\u{308}"]);
    };
    same(NONE, new, all(&[]));
    same(NONE, new, all(&[decomposed]));
    same(NONE, new, all(&[".", &format!(":!{decomposed}")]));

    // Git adds a second entry for the same file.
    let old = |repo: &Path| {
        git::run(repo, &["config", "core.precomposeUnicode", "false"]);
        files(repo, &[decomposed, &format!("d{decomposed}/x")]);
        commit_all(repo);
        git::run(repo, &["config", "core.precomposeUnicode", "true"]);
        write(repo, decomposed, "changed\n");
        files(repo, &[&format!("d{decomposed}/new")]);
    };
    let expected = format!("d{decomposed}/new d{decomposed}/x {decomposed}");
    assert_eq!(listed(NONE, old, all(&[])), expected);
    let expected = format!("d{decomposed}/x {decomposed}");
    assert_eq!(listed(NONE, old, all(&[composed])), expected);
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    old(&repo);
    run_ours(&repo, all(&[])).expect("added");
    assert_eq!(git::run(&repo, &["diff", "--name-only"]), "");
}

#[cfg(unix)]
#[test]
fn what_is_not_a_file_is_not_added() {
    let new = |repo: &Path| {
        files(repo, &["a"]);
        fifo(repo, "fifo");
    };
    same(NONE, new, all(&[]));
    refused(NONE, new, all(&["fifo"]), unmatched("fifo"));
    let old = |repo: &Path| {
        files(repo, &["a", "d/x"]);
        commit_all(repo);
        remove(repo, "a");
        remove(repo, "d");
        fifo(repo, "a");
        fifo(repo, "d");
    };
    refused(NONE, old, all(&[]), unsupported);
    refused(NONE, old, tracked(&["a"]), unsupported);
    same(NONE, old, tracked(&["d"]));
}

#[cfg(unix)]
#[test]
fn what_cannot_be_read_is_not_taken_for_deleted() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    files(dir.path(), &["file"]);
    set_mode(dir.path(), "file", 0);
    if std::fs::read(dir.path().join("file")).is_ok() {
        // Permissions do not apply to root.
        return;
    }
    let setup = |repo: &Path| {
        files(repo, &["a", "locked/tracked", "file"]);
        commit_all(repo);
        write(repo, "a", "changed\n");
    };
    let check = |path: &str, mode: u32, op: Op<'_>, expected: Option<&str>| {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
        setup(&repo);
        write(&repo, "locked/.gitignore", "*.o\n");
        write(&repo, "file", "changed\n");
        let before = std::fs::read(repo.join(".git/index")).expect("read the index");
        set_mode(&repo, path, mode);
        let result = run_ours(&repo, op);
        set_mode(&repo, path, 0o755);
        match expected {
            Some(changed) => {
                result.expect("updated");
                assert_eq!(
                    git::run(&repo, &["diff", "--cached", "--name-only"]),
                    changed
                );
            }
            None => {
                let err = result.expect_err("refused");
                assert!(unreadable(&err), "{err:?}");
                let after = std::fs::read(repo.join(".git/index")).expect("read the index");
                assert_eq!(after, before);
            }
        }
    };
    check("locked", 0, all(&[]), None);
    check("locked", 0, tracked(&[]), None);
    check("locked", 0o600, all(&["locked"]), None);
    check("locked", 0, all(&["a"]), Some("a"));
    check("locked", 0, all(&[".", ":!locked", ":!file"]), Some("a"));
    check("file", 0, all(&[]), None);
    check("locked/.gitignore", 0, all(&[]), None);
}

#[cfg(unix)]
#[test]
fn rules_that_cannot_be_read_are_an_error() {
    let is_ignore = |err: &Error| matches!(err, Error::Ignore(_));
    let locked = |repo: &Path, path: &str| {
        write(repo, path, "secret\n");
        set_mode(repo, path, 0);
        std::fs::read(repo.join(path)).is_err()
    };
    let dir = tempfile::tempdir().expect("create temporary directory");
    // Permissions do not apply to root.
    if locked(dir.path(), "rules") {
        let rules = dir.path().join("rules");
        let rules = rules.to_str().expect("a path in UTF-8");
        let config = &[("core.excludesFile", rules)];
        refused(config, changes, all(&[]), is_ignore);
        same(config, changes, tracked(&[]));
        assert!(!listed(config, changes, all(&[]).ignored()).is_empty());
        let info = |repo: &Path| {
            changes(repo);
            locked(repo, ".git/info/exclude");
        };
        refused(NONE, info, all(&[]), is_ignore);

        // A repository that cannot be read is not a plain directory.
        let nested = |repo: &Path| {
            nested(repo, "sub");
            set_mode(repo, "sub/.git", 0);
        };
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
        nested(&repo);
        let err = run_ours(&repo, all(&[])).expect_err("refused");
        set_mode(&repo, "sub/.git", 0o755);
        assert!(unreadable(&err), "{err:?}");
        assert!(!repo.join(".git/index").exists());
    }
    // Relative to the top of the worktree. A file that is not there, and an empty path, have no
    // rules. The prefix leaves the setting out if the file is missing.
    for value in [
        "rules",
        "./rules",
        "missing",
        "",
        ":(optional)rules",
        ":(optional)missing",
    ] {
        let relative = |repo: &Path| {
            files(repo, &["a.skipped", "b"]);
            write(repo, "rules", "*.skipped\n");
        };
        same(&[("core.excludesFile", value)], relative, all(&[]));
    }
    let without_value = |repo: &Path| {
        files(repo, &["a"]);
        let path = repo.join(".git/config");
        let config = std::fs::read_to_string(&path).expect("read the configuration");
        std::fs::write(&path, config + "[core]\n\texcludesFile\n").expect("write it");
    };
    refused(NONE, without_value, all(&[]), unsupported);

    // Git does not read rules through a link.
    let linked = |repo: &Path| {
        files(repo, &["a", "b"]);
        write(repo, "rules", "a\n");
        link(repo, "rules", ".gitignore");
    };
    same(NONE, linked, all(&[]));
}

#[test]
fn filters_run_only_if_allowed() {
    let config = &[("filter.up.clean", "tr a-z A-Z")];
    let setup = |repo: &Path| {
        write(repo, ".gitattributes", "*.up filter=up\n");
        files(repo, &["d/a.up", "b"]);
    };
    refused(config, setup, all(&[]), unsupported);
    let dir = tempfile::tempdir().expect("create temporary directory");
    let theirs = repository(dir.path(), "theirs", Format::Sha1, config);
    let ours = repository(dir.path(), "ours", Format::Sha1, config);
    setup(&theirs);
    setup(&ours);
    run_git(&theirs, all(&[]));
    let update = |interrupted: bool| {
        index::update(&driver::open(&ours))
            .add_all([""; 0])
            .run_filters(true)
            .execute(
                &mut gitperoxide::gix::progress::Discard,
                &AtomicBool::new(interrupted),
            )
    };
    let err = update(true).expect_err("interrupted");
    assert!(matches!(err, Error::Interrupted), "{err:?}");
    assert!(!ours.join(".git/index").exists());
    update(false).expect("added");
    assert_eq!(Snapshot::take(&ours), Snapshot::take(&theirs));
}

/// A worktree that is gone does not empty the index.
#[test]
fn a_missing_worktree_is_an_error() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let worktree = dir.path().join("worktree");
    std::fs::create_dir(&worktree).expect("create a directory");
    files(&worktree, &["a"]);
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    let path = worktree.to_str().expect("a path in UTF-8");
    git::run(&repo, &["config", "core.worktree", path]);
    run_ours(&repo, all(&[])).expect("added");
    let opened = driver::open(&repo);
    let before = std::fs::read(repo.join(".git/index")).expect("read the index");
    std::fs::remove_dir_all(&worktree).expect("remove a directory");
    for update in [
        index::update(&opened).add_all([""; 0]),
        index::update(&opened).update_tracked([""; 0]),
    ] {
        let err = update
            .execute(
                &mut gitperoxide::gix::progress::Discard,
                &AtomicBool::new(false),
            )
            .expect_err("refused");
        assert!(unreadable(&err), "{err:?}");
    }
    let after = std::fs::read(repo.join(".git/index")).expect("read the index");
    assert_eq!(after, before);
}

#[test]
fn operations_apply_in_their_order() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    files(&repo, &["a", "b"]);
    commit_all(&repo);
    write(&repo, "a", "changed\n");
    files(&repo, &["new"]);
    let opened = driver::open(&repo);
    let blob = opened.write_blob("generated\n").expect("write a blob");
    let run = |update: index::Prepare<'_>| {
        update
            .execute(
                &mut gitperoxide::gix::progress::Discard,
                &AtomicBool::new(false),
            )
            .expect("updated");
        git::run(&repo, &["ls-files"]).replace('\n', " ")
    };
    let kind = gitperoxide::gix::objs::tree::EntryKind::Blob;
    let everything = || index::update(&opened).add_all([""; 0]);
    assert_eq!(
        run(everything().add_entry("only-in-index", kind, blob)),
        "a b new only-in-index"
    );
    // Its file is not in the worktree.
    assert_eq!(run(everything().remove("new")), "a b");
    assert_eq!(
        run(index::update(&opened).remove("b").add_all(["b"])),
        "a b"
    );
    // A failure of a later one undoes what came before.
    let err = index::update(&opened)
        .remove("b")
        .add_all(["nowhere"])
        .execute(
            &mut gitperoxide::gix::progress::Discard,
            &AtomicBool::new(false),
        )
        .expect_err("refused");
    assert!(unmatched("nowhere")(&err), "{err:?}");
    assert_eq!(git::run(&repo, &["ls-files"]), "a\nb");
}

/// An executable file is one by its entry only.
#[cfg(windows)]
#[test]
fn unchanged_entries_with_modes_that_windows_lacks_stay() {
    let config = &[("core.fileMode", "true")];
    let setup = |repo: &Path| {
        files(repo, &["script", "a"]);
        git::run(repo, &["add", "script", "a"]);
        git::run(repo, &["update-index", "--chmod=+x", "script"]);
        git::run(repo, &["commit", "--quiet", "-m", "commit"]);
        write(repo, "a", "changed\n");
    };
    assert_eq!(listed(config, setup, all(&[])), "a script");
    let changed = |repo: &Path| {
        setup(repo);
        write(repo, "script", "changed\n");
    };
    refused(config, changed, all(&[]), unsupported);
}

/// Needs the privilege to create symbolic links, as on the runners of GitHub.
#[cfg(windows)]
#[test]
fn unchanged_links_stay_on_windows() {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let dir = tempfile::tempdir().expect("create temporary directory");
    files(dir.path(), &["file"]);
    if symlink_file("file", dir.path().join("link")).is_err() {
        return;
    }
    let setup = |repo: &Path| {
        files(repo, &["file", "d/x"]);
        symlink_file("file", repo.join("to-file")).expect("create a link");
        symlink_file("d\\x", repo.join("to-below")).expect("create a link");
        symlink_dir("d", repo.join("to-dir")).expect("create a link");
        commit_all(repo);
        write(repo, "file", "changed\n");
    };
    let config = &[("core.symlinks", "true")];
    same(config, setup, all(&[]));
    let changed = |repo: &Path| {
        setup(repo);
        remove(repo, "to-file");
        symlink_file("elsewhere", repo.join("to-file")).expect("create a link");
    };
    refused(config, changed, all(&[]), unsupported);
}

#[cfg(windows)]
#[test]
fn files_below_a_junction_are_not_taken_for_deleted() {
    let junction = |repo: &Path, target: &str, path: &str| {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(repo.join(path))
            .arg(repo.join(target))
            .output()
            .expect("run mklink");
        assert!(made.status.success(), "{made:?}");
    };
    let tracked_below = |repo: &Path| {
        files(repo, &["d/x", "e/x"]);
        commit_all(repo);
        remove(repo, "d");
        junction(repo, "e", "d");
    };
    refused(NONE, tracked_below, all(&[]), unsupported);
    refused(NONE, tracked_below, tracked(&[]), unsupported);
    let new = |repo: &Path| {
        files(repo, &["e/x"]);
        write(repo, ".gitignore", "ignored\n");
        junction(repo, "e", "ignored");
    };
    assert_eq!(listed(NONE, new, all(&[])), ".gitignore e/x");
    let selected = |repo: &Path| {
        files(repo, &["e/x"]);
        junction(repo, "e", "j");
    };
    refused(NONE, selected, all(&["*x"]), unsupported);
    assert_eq!(listed(NONE, selected, all(&[".", ":!j"])), "e/x");
}

//! Updates of the index and trees written from it.
//!
//! Scenarios that succeed run with the git CLI and with gitperoxide, each in a repository made the
//! same way, and compare the index, the worktree, `git status` and the tree of the index.
//! Failures check that gitperoxide left the index file as it was.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

use gitperoxide::gix;
use gitperoxide::gix::bstr::ByteSlice;
use gitperoxide::gix::index::entry::{Flags, Mode, Stat};
use gitperoxide::gix::objs::tree::EntryKind;
use gitperoxide::index::{self, Error, Outcome, Prepare};
use gitperoxide_testsuite::driver;
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::snapshot::Snapshot;

/// A step of an update.
#[derive(Debug, Clone, Copy)]
enum Op<'a> {
    Add(&'a str),
    /// The mode, the content of the blob, and the path.
    Entry(EntryKind, &'a str, &'a str),
    Remove(&'a str),
    /// `rm --cached -f` for all removals of the update.
    Discard,
}

use Op::{Add, Discard, Entry, Remove};

type Config<'a> = &'a [(&'a str, &'a str)];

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

fn remove_file(repo: &Path, path: &str) {
    std::fs::remove_file(repo.join(path)).expect("remove a file");
}

#[cfg(unix)]
fn link(repo: &Path, target: &str, path: &str) {
    std::os::unix::fs::symlink(target, repo.join(path)).expect("create a symbolic link");
}

#[cfg(unix)]
fn set_executable(repo: &Path, path: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(repo.join(path), PermissionsExt::from_mode(0o755))
        .expect("set permissions");
}

/// Put a blob of each content into the index at `path`, with its stage and mode.
fn stage(repo: &Path, path: &str, stages: &[(u32, &str, &str)]) {
    let mut info = String::new();
    for (stage, mode, content) in stages {
        let id = if *mode == "160000" {
            (*content).to_owned()
        } else {
            blob(repo, content)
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

fn blob(repo: &Path, content: &str) -> String {
    git::blob(repo, content.as_bytes())
}

/// A modification time long before any repository of a test is made.
fn past() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000)
}

fn set_mtime(path: &Path, time: SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(time))
        .expect("set the modification time");
}

fn mode_name(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Blob => "100644",
        EntryKind::BlobExecutable => "100755",
        EntryKind::Link => "120000",
        EntryKind::Commit => "160000",
        EntryKind::Tree => "040000",
    }
}

fn run_git(repo: &Path, ops: &[Op<'_>]) {
    let discard = ops.iter().any(|op| matches!(op, Discard));
    // Additions in a row go to one process, which takes most of the time of a scenario.
    let mut additions = vec!["--literal-pathspecs", "add", "-f", "--"];
    for (number, op) in ops.iter().enumerate() {
        match op {
            Add(path) => {
                additions.push(path);
                if !matches!(ops.get(number + 1), Some(Add(_))) {
                    git::run(repo, &additions);
                    additions.truncate(4);
                }
            }
            Entry(kind, content, path) => {
                let id = match kind {
                    EntryKind::Commit => (*content).to_owned(),
                    _ => blob(repo, content),
                };
                let info = format!("{},{id},{path}", mode_name(*kind));
                git::run(
                    repo,
                    &["update-index", "--add", "--replace", "--cacheinfo", &info],
                );
            }
            Remove(path) => {
                let mut args = vec!["--literal-pathspecs", "rm", "--cached", "--quiet"];
                if discard {
                    args.push("-f");
                }
                args.extend(["--", path]);
                git::run(repo, &args);
            }
            Discard => {}
        }
    }
}

fn prepare<'repo>(repo: &'repo gix::Repository, ops: &[Op<'_>]) -> Prepare<'repo> {
    let mut update = index::update(repo);
    for op in ops {
        update = match op {
            Add(path) => update.add(*path),
            Entry(kind, content, path) => {
                let id = match kind {
                    EntryKind::Commit => {
                        gix::ObjectId::from_hex(content.as_bytes()).expect("a valid id")
                    }
                    _ => repo
                        .write_blob(content.as_bytes())
                        .expect("write a blob")
                        .detach(),
                };
                update.add_entry(*path, *kind, id)
            }
            Remove(path) => update.remove(*path),
            Discard => update.discard_staged(true),
        };
    }
    update
}

fn execute(update: Prepare<'_>) -> Result<Outcome, Error> {
    update.execute(&mut gix::progress::Discard, &AtomicBool::new(false))
}

fn run_ours(repo: &Path, ops: &[Op<'_>]) -> Result<Outcome, Error> {
    execute(prepare(&driver::open(repo), ops).run_filters(true))
}

fn write_tree(repo: &Path) -> Result<String, Error> {
    let repo = driver::open(repo);
    let index = index::read(&repo)?;
    index::write_tree(&repo, &index).map(|id| id.to_string())
}

/// Compare what git and gitperoxide leave after `ops`, in repositories made by `setup`.
#[track_caller]
fn same(config: Config<'_>, setup: impl Fn(&Path), ops: &[Op<'_>]) {
    for format in Format::ALL {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let theirs = repository(dir.path(), "theirs", format, config);
        let ours = repository(dir.path(), "ours", format, config);
        setup(&theirs);
        setup(&ours);
        run_git(&theirs, ops);
        run_ours(&ours, ops).unwrap_or_else(|err| panic!("{ops:?}: {err}: {err:?}"));
        let expected = Snapshot::take(&theirs);
        assert_eq!(Snapshot::take(&ours), expected, "{format:?} {ops:?}");
        // The tree that git writes has to be there after ours was written.
        let tree = git::output(&theirs, &["write-tree"]);
        match write_tree(&ours) {
            Ok(id) => {
                assert_eq!(id, String::from_utf8_lossy(&tree.stdout).trim());
                git::run(&ours, &["ls-tree", "-r", "-t", &id]);
            }
            Err(Error::Unmerged(_)) => assert!(!tree.status.success(), "{ops:?}"),
            Err(err) => panic!("{err:?}"),
        }
    }
}

/// Check that `ops` fail with an error that `matches` in a repository made by `setup`, and leave
/// the index file as it was, without a lock.
#[track_caller]
fn refused(
    config: Config<'_>,
    setup: impl Fn(&Path),
    ops: &[Op<'_>],
    matches: impl Fn(&Error) -> bool,
) {
    refused_with(config, setup, |repo| execute(prepare(repo, ops)), matches);
}

#[track_caller]
fn refused_with(
    config: Config<'_>,
    setup: impl Fn(&Path),
    run: impl Fn(&gix::Repository) -> Result<Outcome, Error>,
    matches: impl Fn(&Error) -> bool,
) {
    for format in Format::ALL {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let path = repository(dir.path(), "repo", format, config);
        setup(&path);
        let index = path.join(".git/index");
        let before = std::fs::read(&index).ok();
        let err = run(&driver::open(&path)).expect_err("a failure");
        assert!(matches(&err), "{err}: {err:?}");
        assert_eq!(std::fs::read(&index).ok(), before);
        assert!(!path.join(".git/index.lock").exists());
    }
}

fn unsupported(err: &Error) -> bool {
    matches!(err, Error::Unsupported(_))
}

fn invalid(err: &Error) -> bool {
    matches!(err, Error::InvalidPath { .. })
}

fn beyond(err: &Error) -> bool {
    matches!(err, Error::Beyond { .. })
}

fn staged_changes(err: &Error) -> bool {
    matches!(err, Error::StagedChanges(_))
}

const NONE: Config<'static> = &[];

#[test]
fn files_are_added() {
    same(
        NONE,
        |repo| {
            write(repo, ".gitignore", "ignored\n");
            write(repo, "changed", "one\n");
            write(repo, "kept", "kept\n");
            commit_all(repo);
            write(repo, "changed", "two, and longer\n");
            write(repo, "new", "new\n");
            write(repo, "empty", "");
            write(repo, "a/b/c", "deep\n");
            write(repo, "a-b", "before a/b\n");
            write(repo, "a.c", "between\n");
            write(repo, "ignored", "ignored\n");
            write(repo, "left", "not added\n");
        },
        &[
            Add("changed"),
            Add("new"),
            Add("empty"),
            Add("a/b/c"),
            Add("a.c"),
            Add("a-b"),
            Add("ignored"),
            Add("new"),
        ],
    );
}

#[cfg(unix)]
#[test]
fn modes_and_links_are_added() {
    same(
        NONE,
        |repo| {
            write(repo, "plain", "1\n");
            write(repo, "to-link", "2\n");
            commit_all(repo);
            set_executable(repo, "plain");
            write(repo, "script", "3\n");
            set_executable(repo, "script");
            link(repo, "nowhere/at all", "link");
            remove_file(repo, "to-link");
            link(repo, "plain", "to-link");
        },
        &[Add("plain"), Add("script"), Add("link"), Add("to-link")],
    );
}

#[test]
fn a_linked_worktree_has_its_own_index() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let main = repository(dir.path(), "main", Format::Sha1, NONE);
    write(&main, "file", "1\n");
    commit_all(&main);
    git::run(&main, &["worktree", "add", "--quiet", "../linked"]);
    let linked = dir.path().join("linked");
    write(&linked, "new", "2\n");
    let before = Snapshot::take(&main);
    run_ours(&linked, &[Add("new")]).expect("added");
    assert_eq!(git::run(&linked, &["ls-files"]), "file\nnew");
    assert_eq!(Snapshot::take(&main), before);
}

#[test]
fn an_index_that_has_everything_is_not_written() {
    for format in Format::ALL {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = repository(dir.path(), "repo", format, NONE);
        write(&repo, "file", "1\n");
        commit_all(&repo);
        let before = std::fs::read(repo.join(".git/index")).expect("read the index");
        for ops in [&[][..], &[Add("file")], &[Add("file"), Add("file")]] {
            let outcome = run_ours(&repo, ops).expect("nothing to do");
            assert!(!outcome.changed);
        }
        let after = std::fs::read(repo.join(".git/index")).expect("read the index");
        assert_eq!(after, before);

        // Only the recorded metadata is outdated.
        set_mtime(&repo.join("file"), past());
        let outcome = run_ours(&repo, &[Add("file")]).expect("added");
        assert!(outcome.changed);
        assert_eq!(git::run(&repo, &["status", "--porcelain"]), "");
    }
}

#[test]
fn files_replace_directories_and_directories_files() {
    let setup = |repo: &Path| {
        write(repo, "p-y", "sorts before p/x\n");
        write(repo, "p/x", "1\n");
        write(repo, "p/y/z", "2\n");
        write(repo, "p0", "sorts after p/x\n");
        write(repo, "f", "3\n");
        commit_all(repo);
        std::fs::remove_dir_all(repo.join("p")).expect("remove a directory");
        write(repo, "p", "a file\n");
        remove_file(repo, "f");
        write(repo, "f/g/h", "below a file\n");
    };
    same(NONE, setup, &[Add("p"), Add("f/g/h")]);
    same(
        NONE,
        setup,
        &[
            Entry(EntryKind::Blob, "entry\n", "p"),
            Entry(EntryKind::BlobExecutable, "entry\n", "f/i"),
        ],
    );
}

#[test]
fn conflicts_are_resolved() {
    let conflict = [
        (1, "100644", "base\n"),
        (2, "100755", "ours\n"),
        (3, "100644", "theirs\n"),
    ];
    let setup = |repo: &Path| {
        write(repo, "other", "1\n");
        commit_all(repo);
        for path in ["both", "gone", "left", "dir/below"] {
            stage(repo, path, &conflict);
        }
        write(repo, "both", "resolved\n");
    };
    same(NONE, setup, &[Add("both"), Remove("gone")]);
    same(
        NONE,
        setup,
        &[
            Add("both"),
            Remove("gone"),
            Remove("left"),
            Remove("dir/below"),
        ],
    );
    // The mode comes from stage 2.
    same(&[("core.fileMode", "false")], setup, &[Add("both")]);
    // An unmerged file stays when a file below it is added, and the other way round only for an
    // entry without a file.
    same(
        NONE,
        |repo| {
            setup(repo);
            write(repo, "left/x", "below\n");
        },
        &[Add("left/x")],
    );
    same(NONE, setup, &[Entry(EntryKind::Blob, "entry\n", "dir")]);
    same(
        NONE,
        |repo| {
            setup(repo);
            write(repo, "dir", "a file\n");
        },
        &[Add("dir")],
    );
}

#[test]
fn modes_and_links_that_the_filesystem_lacks_come_from_the_index() {
    let setup = |repo: &Path| {
        write(repo, "script", "changed\n");
        write(repo, "link", "changed-target");
        write(repo, "new", "new\n");
        stage(repo, "script", &[(0, "100755", "1\n")]);
        stage(repo, "link", &[(0, "120000", "target")]);
    };
    same(
        &[("core.fileMode", "false"), ("core.symlinks", "false")],
        setup,
        &[Add("script"), Add("link"), Add("new")],
    );
    refused(
        &[("core.fileMode", "false"), ("core.symlinks", "false")],
        |repo| {
            setup(repo);
            write(repo, ".gitattributes", "* text\n");
            write(repo, "link", "target\r\n");
        },
        &[Add("link")],
        unsupported,
    );
}

#[test]
fn a_recorded_size_of_zero_does_not_match_an_empty_file() {
    // Sizes are zeroed to have the content compared again; the file is empty only since.
    for ops in [&[Add("file")][..], &[Remove("file"), Discard]] {
        same(
            NONE,
            |repo| {
                write(repo, "file", "1\n");
                commit_all(repo);
                write(repo, "file", "");
                set_mtime(&repo.join("file"), past());
                let gix = driver::open(repo);
                let mut index = index::read(&gix).expect("read the index");
                let metadata = gix::index::fs::Metadata::from_path_no_follow(&repo.join("file"))
                    .expect("lstat");
                index.entries_mut()[0].stat = Stat::from_fs(&metadata).expect("a valid time");
                let mut file = gix::index::File::from_state(index, gix.index_path());
                file.write(Default::default(), Default::default())
                    .expect("write the index");
            },
            ops,
        );
    }
}

/// The time of the index is the one at which it was locked, so what changed since is found, as is
/// what was already hidden in the second of the previous index.
#[test]
fn changes_within_a_second_are_found() {
    for (attributes, before, after) in [
        ("", "one\n", "two\n"),
        ("* text eol=crlf\n", "one\r\n", "two\r\n"),
        ("* filter=none\n", "one\n", "two\n"),
    ] {
        for ops in [&[Add("other")][..], &[Remove("gone")]] {
            for _ in 0..3 {
                let dir = tempfile::tempdir().expect("create temporary directory");
                let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
                write(&repo, ".gitattributes", attributes);
                for path in ["changed", "kept"] {
                    write(&repo, path, before);
                }
                write(&repo, "gone", "gone\n");
                commit_all(&repo);
                write(&repo, "changed", after);
                write(&repo, "other", "one\n");
                run_ours(&repo, ops).expect("updated");
                write(&repo, "other", "two\n");
                let status = git::run(
                    &repo,
                    &["--no-optional-locks", "status", "--porcelain", "-uno"],
                );
                let expected = match ops {
                    [Add(_)] => " M changed\nAM other",
                    _ => " M changed\nD  gone",
                };
                assert_eq!(status.trim_end(), expected.trim_end(), "{attributes:?}");
            }
        }
    }
}

#[test]
fn an_index_from_the_future_does_not_hide_changes() {
    for ahead in [Duration::from_millis(500), Duration::from_secs(100)] {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let path = repository(dir.path(), "repo", Format::Sha1, NONE);
        write(&path, "file", "1\n");
        commit_all(&path);
        set_mtime(&path.join(".git/index"), SystemTime::now() + ahead);
        let repo = driver::open(&path);
        assert_eq!(repo.index().expect("an index").entries().len(), 1);
        write(&path, "new", "one\n");
        run_ours(&path, &[Add("new")]).expect("added");
        assert_eq!(index::read(&repo).expect("an index").entries().len(), 2);
        write(&path, "new", "two\n");
        assert_eq!(git::run(&path, &["status", "--porcelain"]), "AM new");
    }
}

/// Compare every conversion of line endings with `config`.
fn compare_line_endings(config: Config<'_>) {
    let attributes = "*.txt text\n*.auto text=auto\n*.lf eol=lf\n*.crlf eol=crlf\n*.bin -text\n\
                      *.old crlf\n";
    let names = [
        "new.txt",
        "new.auto",
        "new.lf",
        "new.crlf",
        "new.bin",
        "new.old",
        "new",
        "crlf.auto",
        "crlf",
        "ours.auto",
        "ours",
        "theirs.auto",
    ];
    let ops: Vec<Op<'_>> = names.iter().map(|name| Add(name)).collect();
    for content in ["a\r\nb\r\n", "a\r\nb\n", "a\r\n\0", "a\rb\r\n", "a\n"] {
        let setup = |repo: &Path| {
            for name in ["crlf.auto", "crlf"] {
                stage(repo, name, &[(0, "100644", "with\r\n")]);
            }
            for name in ["ours.auto", "ours"] {
                let stages = [(1, "100644", "without\n"), (2, "100644", "with\r\n")];
                stage(repo, name, &stages);
            }
            let stages = [(1, "100644", "without\n"), (3, "100644", "with\r\n")];
            stage(repo, "theirs.auto", &stages);
            for name in names {
                write(repo, name, content);
            }
        };
        same(
            config,
            |repo| {
                setup(repo);
                write(repo, ".gitattributes", attributes);
            },
            &ops,
        );
        // The attributes of the index count where the worktree has none, whatever the mode of the
        // entry is.
        for mode in ["100644", "100755", "120000"] {
            same(
                config,
                |repo| {
                    setup(repo);
                    stage(repo, ".gitattributes", &[(0, mode, attributes)]);
                },
                &ops,
            );
        }
        // A directory in its place counts as an empty file.
        if content == "a\r\nb\r\n" {
            same(
                config,
                |repo| {
                    setup(repo);
                    stage(repo, ".gitattributes", &[(0, "100644", attributes)]);
                    std::fs::create_dir(repo.join(".gitattributes")).expect("create a directory");
                },
                &ops,
            );
        }
    }
}

/// A `.gitattributes` that does not apply to the file need not be readable.
#[cfg(unix)]
#[test]
fn attributes_elsewhere_need_not_be_readable() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("create temporary directory");
    let [theirs, ours] = ["theirs", "ours"].map(|name| {
        let repo = repository(dir.path(), name, Format::Sha1, NONE);
        stage(&repo, "locked/.gitattributes", &[(0, "100644", "* text\n")]);
        write(&repo, "new", "new\n");
        std::fs::create_dir(repo.join("locked")).expect("create a directory");
        repo
    });
    let set_mode = |mode| {
        for repo in [&theirs, &ours] {
            std::fs::set_permissions(repo.join("locked"), PermissionsExt::from_mode(mode))
                .expect("set permissions");
        }
    };
    set_mode(0o000);
    run_git(&theirs, &[Add("new")]);
    let result = run_ours(&ours, &[Add("new")]);
    set_mode(0o755);
    result.expect("updated");
    assert_eq!(Snapshot::take(&ours), Snapshot::take(&theirs));
}

// One test per setting, to run at the same time.

#[test]
fn line_endings_are_converted() {
    compare_line_endings(NONE);
}

#[test]
fn line_endings_are_converted_with_autocrlf() {
    compare_line_endings(&[("core.autocrlf", "true")]);
}

#[test]
fn line_endings_are_converted_with_autocrlf_for_input() {
    compare_line_endings(&[("core.autocrlf", "input")]);
}

#[test]
fn line_endings_are_converted_with_eol() {
    compare_line_endings(&[("core.eol", "crlf")]);
}

/// Files are compared and stored with the global attribute file that git reads: a relative path
/// is one from the root of the worktree, which is not the directory of this process.
#[test]
fn the_global_attribute_file_applies() {
    for (value, safecrlf) in [("attrs", "false"), ("attrs", "true"), ("", "false")] {
        let config = &[("core.attributesFile", value), ("core.safecrlf", safecrlf)];
        same(
            config,
            |repo| {
                write(
                    repo,
                    "attrs",
                    "*.lf text eol=lf\n*.txt text eol=crlf\n*.id ident\n",
                );
                stage(repo, "kept.txt", &[(0, "100644", "a\n")]);
                write(repo, "kept.txt", "a\r\n");
                write(repo, "new.txt", "a\r\nb\r\n");
                write(repo, "new.lf", "a\nb\n");
                write(repo, "new.id", "$Id: x $\n");
            },
            &[
                Add("kept.txt"),
                Add("new.txt"),
                Add("new.lf"),
                Add("new.id"),
            ],
        );
    }
    refused(
        &[("core.attributesFile", "attrs"), ("core.safecrlf", "true")],
        |repo| {
            write(repo, "attrs", "* text eol=lf\n");
            write(repo, "file", "a\r\n");
        },
        &[Add("file")],
        |err| matches!(err, Error::Convert(_)),
    );
}

#[test]
fn attributes_that_changed_do_not_touch_an_unchanged_file() {
    same(
        NONE,
        |repo| {
            write(repo, "file", "a\r\n");
            set_mtime(&repo.join("file"), past());
            commit_all(repo);
            write(repo, ".gitattributes", "* text\n");
        },
        &[Add("file")],
    );
}

#[test]
fn safecrlf_is_checked_for_what_is_added_only() {
    let config = &[("core.safecrlf", "true"), ("core.autocrlf", "input")];
    refused(
        config,
        |repo| write(repo, "file", "a\r\n"),
        &[Add("file")],
        |err| matches!(err, Error::Convert(_)),
    );
    same(config, |repo| write(repo, "file", "a\n"), &[Add("file")]);
    same(
        config,
        |repo| {
            stage(repo, "file", &[(0, "100644", "a\n")]);
            write(repo, "file", "a\r\n");
        },
        &[Remove("file")],
    );
}

/// `ident` for contents put together at random from what matters to it.
#[test]
fn ids_are_collapsed() {
    let parts = [
        "$Id$",
        "$Id:",
        "$Id: ",
        "$",
        "$Id",
        "Id",
        ":",
        " ",
        "\n",
        "\r\n",
        "x",
        "$Id: 1234 $",
        "$Id: a b $",
        "$Id:$",
        "$Id: $",
        "$id$",
        "$Ident$",
        "\t",
        "$$",
    ];
    // A linear congruential generator, so that a failure can be repeated.
    let mut state: u64 = 20_261_223;
    let mut next = |below: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as usize % below
    };
    let contents: Vec<(String, String)> = (0..600)
        .map(|number| {
            let count = 1 + next(9);
            let content = (0..count).map(|_| parts[next(parts.len())]).collect();
            (format!("f{number}"), content)
        })
        .collect();
    let ops: Vec<Op<'_>> = contents.iter().map(|(name, _)| Add(name)).collect();
    for format in Format::ALL {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let theirs = repository(dir.path(), "theirs", format, NONE);
        let ours = repository(dir.path(), "ours", format, NONE);
        for repo in [&theirs, &ours] {
            write(repo, ".gitattributes", "f* ident\nf*0 text\n");
            for (name, content) in &contents {
                write(repo, name, content);
            }
        }
        git::run(&theirs, &["add", "f*"]);
        run_ours(&ours, &ops).expect("added");
        let theirs = git::run(&theirs, &["ls-files", "-s"]);
        let ours = git::run(&ours, &["ls-files", "-s"]);
        for ((their, our), (_, content)) in theirs.lines().zip(ours.lines()).zip({
            let mut sorted = contents.clone();
            sorted.sort();
            sorted
        }) {
            assert_eq!(our, their, "{content:?}");
        }
        assert_eq!(ours, theirs);
    }
}

/// The configuration of the driver of `gitperoxide-filter`.
fn driver_config(kind: &str, options: &str, required: bool) -> Vec<(&'static str, String)> {
    let program = format!(
        "'{}'",
        git::shell_path(Path::new(env!("CARGO_BIN_EXE_gitperoxide-filter")))
    );
    let mut config = match kind {
        "process" => vec![("filter.x.process", format!("{program} process {options}"))],
        _ => vec![(
            "filter.x.clean",
            format!("{program} single clean {options} %f"),
        )],
    };
    config.push(("filter.x.required", required.to_string()));
    config
}

fn borrowed<'a>(config: &'a [(&'static str, String)]) -> Vec<(&'a str, &'a str)> {
    config
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect()
}

fn filtered(repo: &Path) {
    write(repo, ".gitattributes", "*.x filter=x text\n*.y filter=y\n");
    write(repo, "a.x", "smudged\na\r\n");
    write(repo, "b.x", "smudged\nb\n");
    write(repo, "c.y", "without a driver\n");
    write(repo, "plain", "smudged\n");
}

#[test]
fn filter_drivers_clean_files() {
    let ops = [Add("a.x"), Add("b.x"), Add("c.y"), Add("plain")];
    for kind in ["single", "process"] {
        let config = driver_config(kind, "", true);
        same(&borrowed(&config), filtered, &ops);

        // Only where allowed.
        refused(&borrowed(&config), filtered, &ops, unsupported);

        // A required driver that fails stops the update.
        let config = driver_config(kind, "--fail b.x", true);
        refused_with(
            &borrowed(&config),
            filtered,
            |repo| execute(prepare(repo, &ops).run_filters(true)),
            |err| matches!(err, Error::Filter { path, .. } if path == "b.x"),
        );

        // Another one leaves the file as it is.
        let config = driver_config(kind, "--fail b.x", false);
        let setup = |repo: &Path| {
            filtered(repo);
            // `git status` compares the content of a file that is not older than the index, and
            // then prints the error of the driver. It has to do so in both repositories.
            let tomorrow = SystemTime::now() + Duration::from_secs(24 * 60 * 60);
            set_mtime(&repo.join("b.x"), tomorrow);
        };
        same(&borrowed(&config), setup, &ops);
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = repository(dir.path(), "repo", Format::Sha1, &borrowed(&config));
        filtered(&repo);
        let outcome = run_ours(&repo, &ops).expect("added");
        let paths: Vec<_> = outcome.unfiltered.iter().map(|it| &it.path).collect();
        assert_eq!(paths, ["b.x"]);
    }
}

#[test]
fn committed_files_are_removed_without_their_driver() {
    let config = driver_config("single", "", true);
    let config = borrowed(&config);
    let setup = |repo: &Path| {
        filtered(repo);
        commit_all(repo);
        write(repo, "a.x", "changed\n");
        write(repo, "b.x", "smudged\nstaged\n");
        git::run(repo, &["add", "b.x"]);
        // The recorded metadata proves nothing.
        set_mtime(&repo.join("b.x"), past());
    };
    same(&config, setup, &[Remove("a.x"), Remove("b.x")]);
    refused_with(
        &config,
        setup,
        |repo| execute(index::update(repo).remove("a.x").remove("b.x")),
        unsupported,
    );
}

#[test]
fn conversions_that_differ_from_git_are_refused() {
    for attributes in ["* working-tree-encoding=UTF-16\n", "* ident=x\n"] {
        refused(
            NONE,
            |repo| {
                write(repo, ".gitattributes", attributes);
                write(repo, "file", "a\n");
            },
            &[Add("file")],
            unsupported,
        );
    }
    // Attribute files that do not apply to what is added do not matter.
    let bad = |repo: &Path| {
        let long = format!("{} text\n", "x".repeat(2100));
        write(repo, "bad/.gitattributes", &long);
        write(repo, "bad/file", "a\n");
        write(repo, "good/file", "a\n");
    };
    same(NONE, bad, &[Add("good/file")]);
    refused(NONE, bad, &[Add("bad/file")], unsupported);
}

#[test]
fn case_follows_the_index() {
    let config = &[("core.ignoreCase", "true")];
    same(
        config,
        |repo| {
            write(repo, "Dir/Sub/file", "1\n");
            commit_all(repo);
            // Off a filesystem that ignores case, this is another directory.
            write(repo, "dir/sub/new", "2\n");
        },
        &[Add("dir/sub/new")],
    );
    let ours = |ops: &[Op<'_>], entries: &[&str], file: &str| {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = repository(dir.path(), "repo", Format::Sha1, config);
        for path in entries {
            let info = format!("100644,{},{path}", blob(&repo, "1\n"));
            git::run(
                &repo,
                &[
                    "-c",
                    "core.ignoreCase=false",
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &info,
                ],
            );
        }
        write(&repo, file, "2\n");
        run_ours(&repo, ops).map(|_| git::run(&repo, &["ls-files"]))
    };
    let add = |entries: &[&str], file: &str| ours(&[Add(file)], entries, file);
    assert_eq!(add(&["File"], "file").expect("added"), "File");
    assert_eq!(
        add(&["Dir/file", "dir/other"], "dir/file").expect("added"),
        "Dir/file\ndir/other"
    );
    assert_eq!(add(&["Dir/a"], "dIR/b").expect("added"), "Dir/a\nDir/b");
    assert_eq!(add(&["A/B/c"], "a/b/d").expect("added"), "A/B/c\nA/B/d");
    // The name of an entry that is there as it is given wins.
    assert_eq!(add(&["FILE", "file"], "file").expect("added"), "FILE\nfile");
    for (entries, file) in [
        (&["FILE", "File"][..], "file"),
        (&["DIR/a", "Dir/a"], "dir/b"),
        (&["Foo/x"], "foo"),
        (&["Foo"], "foo/x"),
    ] {
        assert!(unsupported(&add(entries, file).expect_err("refused")));
    }
    // An entry goes, and its name with it.
    let ops = [Remove("File"), Discard, Add("file")];
    assert_eq!(ours(&ops, &["File"], "file").expect("added"), "file");
}

#[test]
fn marked_entries_are_not_replaced() {
    for mark in ["--assume-unchanged", "--skip-worktree"] {
        let setup = |repo: &Path| {
            for path in ["marked", "dir/marked", "other"] {
                write(repo, path, "1\n");
            }
            commit_all(repo);
            git::run(repo, &["update-index", mark, "marked", "dir/marked"]);
            write(repo, "marked", "changed\n");
            write(repo, "other", "changed\n");
        };
        // The marks of other entries stay.
        same(NONE, setup, &[Add("other")]);
        refused(NONE, setup, &[Add("marked")], unsupported);
        refused(NONE, setup, &[Add("dir/marked")], unsupported);
        let entry = |path| [Entry(EntryKind::Blob, "2\n", path)];
        refused(NONE, setup, &entry("marked"), unsupported);
        refused(NONE, setup, &entry("marked/x"), unsupported);
        refused(NONE, setup, &entry("dir"), unsupported);
    }
    let marked = |mark: &'static str| {
        move |repo: &Path| {
            write(repo, "file", "1\n");
            commit_all(repo);
            git::run(repo, &["update-index", mark, "file"]);
        }
    };
    same(NONE, marked("--assume-unchanged"), &[Remove("file")]);
    refused(
        NONE,
        marked("--skip-worktree"),
        &[Remove("file")],
        unsupported,
    );
}

#[test]
fn intent_to_add_becomes_an_entry() {
    let setup = |repo: &Path| {
        write(repo, "file", "1\n");
        write(repo, "empty", "");
        write(repo, "dir/left", "2\n");
        git::run(repo, &["add", "-N", "file", "empty", "dir/left"]);
    };
    same(NONE, setup, &[Add("file"), Add("empty")]);
    same(NONE, setup, &[Remove("file"), Remove("dir/left")]);
}

#[test]
fn names_are_checked_as_git_checks_them() {
    let entry = |path| [Entry(EntryKind::Blob, "1\n", path)];
    let write_file = |repo: &Path| write(repo, "file", "1\n");
    for path in [
        "",
        "/file",
        "file/",
        "a//b",
        "./file",
        "../file",
        "a/../b",
        ".git",
        ".GIT/x",
        "a/.git",
        "a/.git/x",
        "git~1",
        "a\\.git\\b",
        ".git ",
        ".git::$INDEX_ALLOCATION",
        "a\0b",
    ] {
        refused(NONE, write_file, &[Add(path)], invalid);
        refused(NONE, write_file, &entry(path), invalid);
    }
    for path in [".gitmodules", ".GITMODULES", "gitmod~1"] {
        let entry = [Entry(EntryKind::Link, "target", path)];
        refused(NONE, write_file, &entry, invalid);
        let below = format!("{path}/x");
        let entry = [Entry(EntryKind::Link, "target", &below)];
        refused(NONE, write_file, &entry, invalid);
    }
    let hfs = ".g\u{200c}it";
    refused(
        &[("core.protectHFS", "true")],
        write_file,
        &entry(hfs),
        invalid,
    );
    same(&[("core.protectHFS", "false")], write_file, &entry(hfs));
    same(
        &[("core.protectNTFS", "false")],
        write_file,
        &entry("git~1"),
    );
    same(
        NONE,
        write_file,
        &[
            Entry(EntryKind::Blob, "1\n", ".gitmodules"),
            Entry(EntryKind::Link, "target", "sub/.gitmodules-not"),
        ],
    );
    if cfg!(unix) {
        for path in ["aux", "a:b", "x.", "a\\b", "a\\", "a\\\\b", "new\nline"] {
            same(NONE, write_file, &entry(path));
        }
    }
}

#[test]
fn what_is_not_a_file_of_the_worktree_is_not_added() {
    let not_found = |err: &Error| matches!(err, Error::NotFound(_));
    refused(NONE, |_| {}, &[Add("missing")], not_found);
    refused(NONE, |_| {}, &[Add("no/parent")], not_found);
    refused(
        NONE,
        |repo| {
            write(repo, "file", "1\n");
            commit_all(repo);
            remove_file(repo, "file");
        },
        &[Add("file")],
        not_found,
    );
    let tree = |repo: &Path| write(repo, "dir/file", "1\n");
    refused(NONE, tree, &[Add("dir")], unsupported);
    refused(NONE, tree, &[Add("dir/file/x")], beyond);

    let nested = |repo: &Path| {
        write(repo, "sub/dir/file", "1\n");
        git::init(&repo.join("sub"), Format::Sha1, false);
    };
    refused(NONE, nested, &[Add("sub/dir/file")], beyond);
    refused(NONE, nested, &[Add("sub")], unsupported);
    let broken = |repo: &Path| {
        write(repo, "sub/file", "1\n");
        write(repo, "sub/.git", "gitdir: nowhere\n");
    };
    refused(NONE, broken, &[Add("sub/file")], beyond);
    // A directory that is tracked file by file, though it is another repository too.
    same(
        NONE,
        |repo| {
            stage(repo, "sub/dir/other", &[(0, "100644", "1\n")]);
            write(repo, "sub/dir/file", "1\n");
            git::init(&repo.join("sub"), Format::Sha1, false);
        },
        &[Add("sub/dir/file")],
    );
    refused(
        NONE,
        |repo| {
            write(repo, "sub/file", "1\n");
            let id = git::run(repo, &["rev-parse", "--show-object-format"]);
            let len = if id == "sha1" { 40 } else { 64 };
            stage(repo, "sub", &[(0, "160000", &"1".repeat(len))]);
        },
        &[Add("sub/file")],
        beyond,
    );
}

#[cfg(unix)]
#[test]
fn nothing_is_added_through_a_symbolic_link() {
    let setup = |repo: &Path| {
        write(repo, "dir/file", "1\n");
        link(repo, "dir", "link");
        link(repo, "..", "out");
        link(repo, "missing", ".gitmodules");
        let made = std::process::Command::new("mkfifo")
            .arg(repo.join("fifo"))
            .status()
            .expect("run mkfifo");
        assert!(made.success());
    };
    refused(NONE, setup, &[Add("link/file")], beyond);
    refused(NONE, setup, &[Add("out/x")], beyond);
    refused(NONE, setup, &[Add("fifo")], unsupported);
    refused(NONE, setup, &[Add(".gitmodules")], invalid);
}

#[test]
fn entries_are_removed() {
    let setup = |repo: &Path| {
        for path in ["same", "head", "file", "gone", "dir", "a/b/c", "a/d"] {
            write(repo, path, "1\n");
        }
        commit_all(repo);
        write(repo, "file", "2\n");
        write(repo, "gone", "2\n");
        write(repo, "dir", "2\n");
        git::run(repo, &["add", "-A"]);
        write(repo, "head", "3\n");
        remove_file(repo, "gone");
        remove_file(repo, "dir");
        write(repo, "dir/x", "a directory\n");
        set_mtime(&repo.join("file"), past());
    };
    let ops = [
        Remove("same"),
        Remove("head"),
        Remove("file"),
        Remove("gone"),
        Remove("dir"),
        Remove("a/b/c"),
    ];
    same(NONE, setup, &ops);
    refused(NONE, setup, &[Remove("a/b")], |err| {
        matches!(err, Error::NotInIndex(_))
    });

    // Before the first commit, everything is compared with the file.
    let unborn = |repo: &Path| {
        write(repo, "file", "1\n");
        git::run(repo, &["add", "file"]);
    };
    same(NONE, unborn, &[Remove("file")]);
}

#[test]
fn staged_content_is_not_lost() {
    let setup = |repo: &Path| {
        write(repo, "file", "1\n");
        commit_all(repo);
        write(repo, "file", "2\n");
        git::run(repo, &["add", "file"]);
        write(repo, "file", "3\n");
    };
    refused(NONE, setup, &[Remove("file")], staged_changes);
    same(NONE, setup, &[Remove("file"), Discard]);
    let assumed = |repo: &Path| {
        setup(repo);
        git::run(repo, &["update-index", "--assume-unchanged", "file"]);
    };
    refused(NONE, assumed, &[Remove("file")], staged_changes);

    if cfg!(unix) {
        // The mode is part of what is staged.
        let mode = |repo: &Path| {
            write(repo, "file", "1\n");
            commit_all(repo);
            git::run(repo, &["update-index", "--chmod=+x", "file"]);
        };
        refused(NONE, mode, &[Remove("file")], staged_changes);
    }
}

#[test]
fn submodules_are_removed_and_added_by_id() {
    for format in Format::ALL {
        let id = "1".repeat(if format == Format::Sha1 { 40 } else { 64 });
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = repository(dir.path(), "repo", format, NONE);
        run_ours(&repo, &[Entry(EntryKind::Commit, &id, "sub")]).expect("added");
        let tree = write_tree(&repo).expect("a tree");
        assert_eq!(git::run(&repo, &["write-tree"]), tree);
        std::fs::create_dir(repo.join("sub")).expect("create a directory");
        write(&repo, "sub/file", "1\n");
        let err = run_ours(&repo, &[Remove("sub")]).expect_err("refused");
        assert!(staged_changes(&err));
        remove_file(&repo, "sub/file");
        run_ours(&repo, &[Remove("sub")]).expect("removed");
        assert_eq!(git::run(&repo, &["ls-files"]), "");
    }
}

#[test]
fn entries_are_added_by_id() {
    same(
        NONE,
        |repo| {
            write(repo, "file", "1\n");
            commit_all(repo);
        },
        &[
            Entry(EntryKind::Blob, "2\n", "file"),
            Entry(EntryKind::BlobExecutable, "3\n", "dir/script"),
            Entry(EntryKind::Link, "file", "dir/link"),
        ],
    );
    for format in Format::ALL {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let path = repository(dir.path(), "repo", format, NONE);
        let repo = driver::open(&path);
        let tree = repo.write_object(gix::objs::Tree::empty());
        let tree = tree.expect("write a tree").detach();
        let missing = gix::ObjectId::from_hex(git::empty_tree(&path).as_bytes()).expect("an id");
        let null = repo.object_hash().null();
        let other = match format {
            Format::Sha1 => gix::hash::Kind::Sha256,
            Format::Sha256 => gix::hash::Kind::Sha1,
        };
        for (kind, id) in [
            (EntryKind::Blob, tree),
            (EntryKind::Blob, missing),
            (EntryKind::Blob, null),
            (EntryKind::Commit, null),
            (EntryKind::Commit, other.empty_blob()),
        ] {
            let err = execute(index::update(&repo).add_entry("x", kind, id));
            assert!(matches!(err, Err(Error::InvalidObject { .. })), "{err:?}");
        }
        let err = execute(index::update(&repo).add_entry("x", EntryKind::Tree, tree));
        assert!(unsupported(&err.expect_err("refused")));
        assert!(!path.join(".git/index").exists());
    }
}

#[test]
fn states_that_are_not_supported_are_refused() {
    let file = |repo: &Path| write(repo, "file", "1\n");
    for config in [
        ("core.sharedRepository", "group"),
        ("core.sparseCheckout", "true"),
        ("attr.tree", "HEAD"),
    ] {
        refused(&[config], file, &[Add("file")], unsupported);
    }
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    file(&repo);
    write(&repo, ".git/index.lock", "");
    let err = run_ours(&repo, &[Add("file")]).expect_err("locked");
    assert!(matches!(err, Error::Locked));
    remove_file(&repo, ".git/index.lock");
    let err = index::update(&driver::open(&repo))
        .add("file")
        .execute(&mut gix::progress::Discard, &AtomicBool::new(true))
        .expect_err("interrupted");
    assert!(matches!(err, Error::Interrupted));
    assert!(!repo.join(".git/index").exists());

    let bare = dir.path().join("bare");
    git::init(&bare, Format::Sha1, true);
    let err = run_ours(&bare, &[Add("file")]).expect_err("bare");
    assert!(matches!(err, Error::NoWorktree));
}

#[test]
fn a_hook_is_refused_unless_skipped() {
    let config = &[
        ("hook.x.event", "post-index-change"),
        ("hook.x.command", "echo ran >ran"),
    ];
    let setup = |repo: &Path| write(repo, "file", "1\n");
    refused(config, setup, &[Add("file")], unsupported);
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, config);
    setup(&repo);
    execute(
        index::update(&driver::open(&repo))
            .add("file")
            .skip_hooks(true),
    )
    .expect("added");
    assert_eq!(
        git::run(&repo, &["--no-optional-locks", "ls-files"]),
        "file"
    );
    assert!(!repo.join("ran").exists());
}

fn state(
    hash: gix::hash::Kind,
    entries: &[(&str, Mode, gix::ObjectId, Flags)],
) -> gix::index::State {
    let mut state = gix::index::State::new(hash);
    for (path, mode, id, flags) in entries {
        state.dangerously_push_entry(
            Stat::default(),
            *id,
            *flags,
            *mode,
            path.as_bytes().as_bstr(),
        );
    }
    state
}

/// gix opens such a repository, and would write where git does not look.
#[test]
fn nothing_is_written_where_objects_are_stored_elsewhere() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    std::fs::write(repo.join("new"), "new\n").expect("write file");
    git::run(&repo, &["config", "core.repositoryFormatVersion", "1"]);
    git::run(
        &repo,
        &["config", "extensions.objectStorage", "files://elsewhere"],
    );
    let result = run_ours(&repo, &[Add("new")]);
    assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
    let result = write_tree(&repo);
    assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
    assert!(!repo.join(".git/index").exists());
    let objects = std::fs::read_dir(repo.join(".git/objects")).expect("list the objects");
    let mut names: Vec<_> = objects
        .map(|entry| entry.expect("an entry").file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["info", "pack"]);
}

/// An edit within the second that the index records, of the same size, shows only with
/// `core.useNanosec`.
#[test]
fn modification_times_are_compared_as_configured() {
    for nanoseconds in ["false", "true"] {
        let config = &[
            ("core.trustCTime", "false"),
            ("core.useNanosec", nanoseconds),
        ];
        same(
            config,
            |repo| {
                write(repo, "file", "one\n");
                set_mtime(&repo.join("file"), past());
                commit_all(repo);
                write(repo, "file", "two\n");
                set_mtime(&repo.join("file"), past() + Duration::from_millis(500));
            },
            &[Add("file")],
        );
    }
}

#[test]
fn trees_are_written_from_any_index() {
    for format in Format::ALL {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let path = repository(dir.path(), "repo", format, NONE);
        let repo = driver::open(&path);
        let empty = write_tree(&path).expect("the empty tree");
        assert_eq!(empty, git::empty_tree(&path));
        // git knows the empty tree without having it.
        assert_eq!(
            git::run(
                &path,
                &[
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectname)"
                ]
            ),
            empty
        );

        let id = repo.write_blob("1\n").expect("write a blob").detach();
        let null = repo.object_hash().null();
        let none = Flags::empty();
        let write = |entries: &[_]| index::write_tree(&repo, &state(repo.object_hash(), entries));
        let tree = write(&[
            ("a-b", Mode::FILE, id, none),
            ("a.c", Mode::FILE, id, none),
            ("a/x", Mode::FILE, id, none),
            ("a0", Mode::FILE, id, none),
            (
                "n/ita",
                Mode::FILE,
                id,
                Flags::EXTENDED | Flags::INTENT_TO_ADD,
            ),
            ("r", Mode::DIR, null, Flags::REMOVE),
        ])
        .expect("a tree");
        assert_eq!(
            git::run(&path, &["ls-tree", "-r", "--name-only", &tree.to_string()]),
            "a-b\na.c\na/x\na0"
        );
        git::fsck(&path);

        let is_invalid = |entries: &[_]| {
            let err = write(entries).expect_err("refused");
            assert!(
                matches!(err, Error::InvalidIndex(_) | Error::InvalidEntry { .. }),
                "{err:?}"
            );
        };
        is_invalid(&[("b", Mode::FILE, id, none), ("a", Mode::FILE, id, none)]);
        is_invalid(&[("a", Mode::FILE, id, none), ("a", Mode::FILE, id, none)]);
        is_invalid(&[
            ("a", Mode::FILE, id, none),
            ("a-", Mode::FILE, id, none),
            ("a/b", Mode::FILE, id, none),
        ]);
        is_invalid(&[("a", Mode::FILE, null, none)]);
        is_invalid(&[("a", Mode::COMMIT, null, none)]);
        is_invalid(&[("a", Mode::DIR, id, none)]);
        let missing = gix::ObjectId::from_hex("2".repeat(null.to_string().len()).as_bytes())
            .expect("a valid id");
        is_invalid(&[("a", Mode::FILE, missing, none)]);
        write(&[("a", Mode::COMMIT, missing, none)]).expect("a submodule");
        let skipped = [(
            "a",
            Mode::FILE,
            missing,
            Flags::EXTENDED | Flags::SKIP_WORKTREE,
        )];
        is_invalid(&skipped);
        let err = write(&[(".git/x", Mode::FILE, id, none)]).expect_err("refused");
        assert!(invalid(&err));
        let unmerged = Flags::from_stage(gix::index::entry::Stage::Ours);
        let err = write(&[("a", Mode::FILE, id, unmerged)]).expect_err("refused");
        assert!(matches!(err, Error::Unmerged(_)));

        git::run(
            &path,
            &["config", "remote.origin.partialCloneFilter", "blob:none"],
        );
        let repo = driver::open(&path);
        index::write_tree(&repo, &state(repo.object_hash(), &skipped)).expect("a partial clone");
        let other = match format {
            Format::Sha1 => gix::hash::Kind::Sha256,
            Format::Sha256 => gix::hash::Kind::Sha1,
        };
        let err = index::write_tree(&repo, &state(other, &[])).expect_err("refused");
        assert!(unsupported(&err));
    }
}

#[test]
fn a_sparse_checkout_has_a_tree() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    write(&repo, "in/file", "1\n");
    write(&repo, "out/file", "2\n");
    commit_all(&repo);
    git::run(&repo, &["sparse-checkout", "set", "in"]);
    let tree = write_tree(&repo).expect("a tree");
    assert_eq!(tree, git::run(&repo, &["write-tree"]));
}

#[test]
fn a_tree_may_be_deeper_than_the_stack() {
    // The threads of tests have a stack of 2 MiB.
    let dir = tempfile::tempdir().expect("create temporary directory");
    let path = repository(dir.path(), "repo", Format::Sha1, NONE);
    let repo = driver::open(&path);
    let id = repo.write_blob("1\n").expect("write a blob").detach();
    let deep = format!("{}file", "d/".repeat(3000));
    let entries = [(deep.as_str(), Mode::FILE, id, Flags::empty())];
    let state = state(repo.object_hash(), &entries);
    let tree = index::write_tree(&repo, &state).expect("a tree");
    let info = format!("100644 {id}\t{deep}\n");
    git::run_with(
        &path,
        &["update-index", "--index-info"],
        info.as_bytes(),
        &[],
    );
    assert_eq!(git::run(&path, &["write-tree"]), tree.to_string());
}

/// A path that was a submodule in `HEAD` may have files below it since.
#[test]
fn files_in_place_of_a_submodule_are_removed() {
    for format in Format::ALL {
        let id = "1".repeat(if format == Format::Sha1 { 40 } else { 64 });
        for (file, removed) in [("1\n", true), ("changed\n", false)] {
            let dir = tempfile::tempdir().expect("create temporary directory");
            let repo = repository(dir.path(), "repo", format, NONE);
            stage(&repo, "sub", &[(0, "160000", &id)]);
            git::run(&repo, &["commit", "--quiet", "-m", "commit"]);
            git::run(&repo, &["update-index", "--force-remove", "sub"]);
            stage(&repo, "sub/file", &[(0, "100644", "1\n")]);
            write(&repo, "sub/file", file);
            let result = run_ours(&repo, &[Remove("sub/file")]);
            if removed {
                result.expect("removed");
                assert_eq!(git::run(&repo, &["ls-files"]), "");
            } else {
                assert!(staged_changes(&result.expect_err("refused")));
            }
        }
    }
}

#[test]
fn unmerged_submodules_are_removed_unless_their_content_is_unknown() {
    let id = "1".repeat(40);
    let other = "2".repeat(40);
    for (ours, removed) in [(&id, true), (&other, false)] {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
        stage(&repo, "sub", &[(0, "160000", &id)]);
        git::run(&repo, &["commit", "--quiet", "-m", "commit"]);
        git::run(&repo, &["update-index", "--force-remove", "sub"]);
        stage(&repo, "sub", &[(1, "160000", &id), (2, "160000", ours)]);
        write(&repo, "sub/file", "1\n");
        match run_ours(&repo, &[Remove("sub")]) {
            Ok(_) => assert!(removed),
            Err(err) => assert!(!removed && staged_changes(&err), "{err:?}"),
        }
    }
}

#[test]
fn an_interrupted_driver_leaves_the_index_alone() {
    let config = driver_config("single", "--hang", true);
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, &borrowed(&config));
    filtered(&repo);
    let gix = driver::open(&repo);
    let interrupt = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            interrupt.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let err = index::update(&gix)
            .add("plain")
            .add("a.x")
            .run_filters(true)
            .execute(&mut gix::progress::Discard, &interrupt)
            .expect_err("interrupted");
        assert!(matches!(err, Error::Interrupted), "{err:?}");
    });
    assert!(!repo.join(".git/index").exists());
    assert!(!repo.join(".git/index.lock").exists());
}

#[test]
fn a_driver_that_fails_while_removing_is_not_reported_as_adding() {
    let config = driver_config("single", "--fail a.x", false);
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, &borrowed(&config));
    write(&repo, ".gitattributes", "*.x filter=x\n");
    write(&repo, "a.x", "1\n");
    stage(&repo, "a.x", &[(0, "100644", "1\n")]);
    let outcome = run_ours(&repo, &[Remove("a.x")]).expect("removed");
    assert!(outcome.changed);
    assert!(outcome.unfiltered.is_empty());
}

#[cfg(unix)]
#[test]
fn attribute_files_that_are_links_are_refused() {
    let setup = |repo: &Path| {
        write(repo, "attributes", "* text\n");
        link(repo, "attributes", ".gitattributes");
        write(repo, "file", "1\n");
    };
    refused(NONE, setup, &[Add("file")], unsupported);
}

#[cfg(unix)]
#[test]
fn a_link_changed_within_a_second_is_found() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
    link(&repo, "one", "link");
    commit_all(&repo);
    remove_file(&repo, "link");
    link(&repo, "two", "link");
    write(&repo, "new", "1\n");
    run_ours(&repo, &[Add("new")]).expect("added");
    assert_eq!(
        git::run(&repo, &["status", "--porcelain"]),
        " M link\nA  new"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn names_are_composed_as_git_composes_them() {
    let decomposed = "e\u{301}";
    let setup = |repo: &Path| write(repo, decomposed, "1\n");
    for value in ["true", "false"] {
        let config = &[("core.precomposeUnicode", value)];
        same(config, setup, &[Add(decomposed)]);
        same(
            config,
            |repo| {
                setup(repo);
                git::run(repo, &["add", decomposed]);
            },
            &[Remove(decomposed)],
        );
    }
}

/// Whether the metadata of the entry is up to date or not.
#[test]
fn a_file_leaves_no_unmerged_entries_below_it() {
    for time in [None, Some(past())] {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = repository(dir.path(), "repo", Format::Sha1, NONE);
        write(&repo, "d", "1\n");
        set_mtime(&repo.join("d"), past() - Duration::from_secs(1));
        git::run(&repo, &["add", "d"]);
        stage(&repo, "d/x", &[(1, "100644", "1\n"), (2, "100644", "2\n")]);
        assert_eq!(git::run(&repo, &["ls-files"]), "d\nd/x\nd/x");
        if let Some(time) = time {
            set_mtime(&repo.join("d"), time);
        }
        run_ours(&repo, &[Add("d")]).expect("added");
        assert_eq!(git::run(&repo, &["ls-files"]), "d");
    }
}

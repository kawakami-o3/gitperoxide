//! Checkouts that run filter drivers (`run_filters(true)`), with the driver in
//! `src/bin/gitperoxide-filter.rs`.
//!
//! Scenarios that succeed run with the git CLI and with gitperoxide, each in a repository made the
//! same way, and compare what the driver was asked (its log), the index, the worktree and the
//! refs. Failures of required drivers check that gitperoxide changed nothing, where git leaves a
//! half-written worktree.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gitperoxide::checkout;
use gitperoxide::gix;
use gitperoxide_testsuite::git::{self, EntryKind, Format};
use gitperoxide_testsuite::snapshot::Snapshot;

use EntryKind::{Executable, File};

type Entry<'a> = (EntryKind, &'a str, &'a str);

/// The filter driver program, as a shell command.
fn program() -> String {
    format!(
        "'{}'",
        git::shell_path(Path::new(env!("CARGO_BIN_EXE_gitperoxide-filter")))
    )
}

/// A repository with `HEAD` at a commit of `head` and the branch `target` at a commit of
/// `target`, with `config` set before anything is checked out. `{driver}` in a value stands for
/// the driver program and `{log}` for the driver's log file, which is emptied once `HEAD` is
/// checked out.
struct Repo {
    _dir: tempfile::TempDir,
    path: PathBuf,
    log: PathBuf,
    target_commit: String,
}

impl Repo {
    fn new(
        format: Format,
        config: &[(&str, &str)],
        head: &[Entry<'_>],
        target: &[Entry<'_>],
    ) -> Repo {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let path = dir.path().join("repo");
        let log = dir.path().join("log");
        git::init(&path, format, false);
        for (key, value) in config {
            let value = value
                .replace("{driver}", &program())
                .replace("{log}", &format!("'{}'", git::shell_path(&log)));
            git::run(&path, &["config", key, &value]);
        }
        let mut parents = Vec::new();
        if !head.is_empty() {
            let tree = git::tree(&path, head);
            let commit = git::commit_tree(&path, &tree, &[], "head");
            git::run(&path, &["reset", "--quiet", "--hard", &commit]);
            parents.push(commit);
        }
        let tree = git::tree(&path, target);
        let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
        let target_commit = git::commit_tree(&path, &tree, &parents, "target");
        git::run(&path, &["update-ref", "refs/heads/target", &target_commit]);
        std::fs::write(&log, "").expect("empty the log");
        Repo {
            _dir: dir,
            path,
            log,
            target_commit,
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn write(&self, path: &str, content: &str) {
        std::fs::write(self.path.join(path), content).expect("write");
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.path.join(path)).expect("read")
    }

    /// The names in the git directory, to find temporary directories left behind.
    fn git_dir_names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.path.join(".git"))
            .expect("read the git directory")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }
}

/// How a scenario checks out.
#[derive(Debug, Clone, Copy)]
enum How {
    Tree(checkout::Mode),
    Switch,
    Detach,
}

const ALL: [How; 4] = [
    How::Tree(checkout::Mode::Safe),
    How::Tree(checkout::Mode::Force),
    How::Switch,
    How::Detach,
];

fn with_git(repo: &Repo, how: How) -> std::process::Output {
    let target = repo.target_commit.as_str();
    match how {
        How::Tree(checkout::Mode::Safe) => {
            let head = git::rev_parse(&repo.path, "HEAD^{tree}")
                .unwrap_or_else(|| git::empty_tree(&repo.path));
            git::output(&repo.path, &["read-tree", "-m", "-u", &head, target])
        }
        How::Tree(_) => git::output(&repo.path, &["read-tree", "--reset", "-u", target]),
        How::Switch => git::output(&repo.path, &["switch", "--quiet", "target"]),
        How::Detach => git::output(&repo.path, &["switch", "--quiet", "--detach", target]),
    }
}

fn prepare<'repo>(
    repo: &'repo gix::Repository,
    target: &str,
    how: How,
) -> checkout::Prepare<'repo> {
    let id = gix::ObjectId::from_hex(target.as_bytes()).expect("an object id");
    match how {
        How::Tree(mode) => checkout::tree(repo, id, mode),
        How::Switch => {
            let name: &gix::refs::FullNameRef =
                "refs/heads/target".try_into().expect("a valid name");
            checkout::switch(repo, name, checkout::Mode::Safe)
        }
        How::Detach => checkout::detach(repo, id, checkout::Mode::Safe),
    }
}

fn with_gitperoxide_interrupted(
    repo: &Repo,
    how: How,
    interrupt: &AtomicBool,
) -> Result<checkout::Outcome, checkout::Error> {
    let opened = gix::open_opts(&repo.path, gix::open::Options::isolated()).expect("open");
    prepare(&opened, &repo.target_commit, how)
        .run_filters(true)
        .execute(&mut gix::progress::Discard, interrupt)
}

fn with_gitperoxide(repo: &Repo, how: How) -> Result<checkout::Outcome, checkout::Error> {
    with_gitperoxide_interrupted(repo, how, &AtomicBool::new(false))
}

/// The paths of `unfiltered`, sorted.
fn paths(errors: &[checkout::PathError]) -> Vec<String> {
    let mut paths: Vec<String> = errors.iter().map(|error| error.path.to_string()).collect();
    paths.sort();
    paths
}

/// Check out with git and with gitperoxide, each in a repository from `setup`, and expect both
/// to succeed with the same log, snapshot and file contents. gitperoxide reports `unfiltered`;
/// git's standard error is not compared. Return the log.
fn compare(how: How, setup: impl Fn(Format) -> Repo, unfiltered: &[&str]) -> String {
    let mut logs = Vec::new();
    for format in Format::ALL {
        let git_repo = setup(format);
        let out = with_git(&git_repo, how);
        assert!(
            out.status.success(),
            "{format:?} {how:?}: git failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let git_log = git_repo.log();

        let repo = setup(format);
        let before = repo.git_dir_names();
        let outcome = with_gitperoxide(&repo, how)
            .unwrap_or_else(|err| panic!("{format:?} {how:?}: gitperoxide failed: {err:?}"));
        let log = repo.log();
        assert_eq!(
            log, git_log,
            "{format:?} {how:?}: the driver was asked otherwise"
        );
        assert_eq!(
            paths(&outcome.unfiltered),
            unfiltered,
            "{format:?} {how:?}: unfiltered files"
        );
        assert_eq!(
            Snapshot::take(&repo.path),
            Snapshot::take(&git_repo.path),
            "{format:?} {how:?}: git and gitperoxide disagree"
        );
        assert_eq!(
            repo.git_dir_names(),
            before,
            "{format:?} {how:?}: something was left in the git directory"
        );
        logs.push(log);
    }
    logs.swap_remove(0)
}

/// Check out with gitperoxide and expect `expected` to accept the error, with nothing changed
/// and nothing left in the git directory.
fn refused(repo: &Repo, how: How, expected: impl Fn(&checkout::Error) -> bool) {
    let index = std::fs::read(repo.path.join(".git/index")).ok();
    let names = repo.git_dir_names();
    let before = Snapshot::take(&repo.path);
    let result = with_gitperoxide(repo, how);
    assert!(
        matches!(&result, Err(err) if expected(err)),
        "{how:?}: unexpected result {result:?}"
    );
    assert_eq!(
        std::fs::read(repo.path.join(".git/index")).ok(),
        index,
        "{how:?}: the index changed"
    );
    assert_eq!(
        repo.git_dir_names(),
        names,
        "{how:?}: the git directory changed"
    );
    assert_eq!(
        Snapshot::take(&repo.path),
        before,
        "{how:?}: the repository changed"
    );
}

const HEAD: &[Entry<'static>] = &[
    (File, ".gitattributes", "*.bin filter=x\n"),
    (File, "a", "a\n"),
];

/// `HEAD` and a target with the given `.bin` files added and `a` changed.
fn target(files: &[Entry<'static>]) -> Vec<Entry<'static>> {
    let mut entries = vec![
        (File, ".gitattributes", "*.bin filter=x\n"),
        (File, "a", "a2\n"),
    ];
    entries.extend_from_slice(files);
    entries
}

const FILES: &[Entry<'static>] = &[
    (File, "one.bin", "one\n"),
    (File, "dir/two.bin", "two\n"),
    (Executable, "three.bin", "three\n"),
    (File, "with space and 'quote'!.bin", "four\n"),
];

#[test]
fn single_file_drivers_convert_as_git_does() {
    let log = compare(
        How::Tree(checkout::Mode::Safe),
        |format| {
            Repo::new(
                format,
                &[("filter.x.smudge", "{driver} single smudge --log {log} %f")],
                HEAD,
                &target(FILES),
            )
        },
        &[],
    );
    assert!(log.contains("smudge with space and 'quote'!.bin"), "{log}");
    for how in ALL {
        compare(
            how,
            |format| {
                Repo::new(
                    format,
                    &[
                        ("filter.x.smudge", "{driver} single smudge --log {log} %f"),
                        ("filter.x.clean", "{driver} single clean"),
                    ],
                    HEAD,
                    &target(FILES),
                )
            },
            &[],
        );
    }
}

#[test]
fn process_drivers_convert_as_git_does() {
    for how in ALL {
        let log = compare(
            how,
            |format| {
                Repo::new(
                    format,
                    &[("filter.x.process", "{driver} process --log {log}")],
                    HEAD,
                    &target(FILES),
                )
            },
            &[],
        );
        assert!(log.starts_with("start\n"), "{how:?}: {log}");
    }
}

#[test]
fn delayed_files_are_fetched_as_git_fetches_them() {
    let mut files = FILES.to_vec();
    files.extend([(File, "five.bin", "5\n"), (File, "six.bin", "6\n")]);
    for how in ALL {
        let log = compare(
            how,
            |format| {
                Repo::new(
                    format,
                    &[("filter.x.process", "{driver} process --delay --log {log}")],
                    HEAD,
                    &target(&files),
                )
            },
            &[],
        );
        assert!(log.contains("can-delay=1"), "{how:?}: {log}");
        assert!(log.contains("list\n"), "{how:?}: {log}");
    }
}

#[test]
fn conversions_combine_with_end_of_line_and_ident() {
    let attributes = "*.bin filter=x eol=crlf\nident.bin filter=x ident\n";
    let head = [(File, ".gitattributes", attributes), (File, "a", "a\n")];
    let target = [
        (File, ".gitattributes", attributes),
        (File, "a", "a\n"),
        (File, "lines.bin", "one\ntwo\n"),
        (File, "ident.bin", "$Id$\n"),
    ];
    for driver in [
        "{driver} single smudge --log {log}",
        "{driver} process --log {log}",
    ] {
        let key = if driver.contains("process") {
            "filter.x.process"
        } else {
            "filter.x.smudge"
        };
        compare(
            How::Tree(checkout::Mode::Force),
            |format| Repo::new(format, &[(key, driver)], &head, &target),
            &[],
        );
    }
}

#[test]
fn drivers_without_commands_and_other_names_convert_nothing() {
    let attributes = "*.bin filter=x\n*.two filter=y\n*.none filter=undefined\n";
    let head = [(File, ".gitattributes", attributes)];
    let target = [
        (File, ".gitattributes", attributes),
        (File, "a.bin", "a\n"),
        (File, "b.two", "b\n"),
        (File, "c.none", "c\n"),
    ];
    for config in [
        &[
            ("filter.x.smudge", "{driver} single smudge --log {log}"),
            ("filter.y.process", "{driver} process --log {log}"),
        ][..],
        &[("filter.x.smudge", ""), ("filter.y.process", "")],
        &[
            ("filter.x.clean", "{driver} single clean"),
            ("filter.y.required", "false"),
        ],
        &[
            ("filter.x.process", ""),
            ("filter.x.smudge", "{driver} single smudge --log {log}"),
        ],
        &[(
            "filter.y.process",
            "{driver} process --caps clean --log {log}",
        )],
    ] {
        compare(
            How::Tree(checkout::Mode::Safe),
            |format| Repo::new(format, config, &head, &target),
            &[],
        );
    }
}

/// Drivers that are not required leave the file unconverted where they fail, as git does, and
/// gitperoxide reports them.
#[test]
fn failures_of_drivers_that_are_not_required_leave_files_unconverted() {
    let files = [
        (File, "one.bin", "one\n"),
        (File, "two.bin", "two\n"),
        (File, "three.bin", "three\n"),
    ];
    for (driver, unfiltered) in [
        (
            (
                "filter.x.smudge",
                "{driver} single smudge --fail two.bin %f",
            ),
            &["two.bin"][..],
        ),
        (
            ("filter.x.smudge", "{driver} single smudge --skip-input %f"),
            &[],
        ),
        (
            ("filter.x.smudge", "'/no such program' %f"),
            &["one.bin", "three.bin", "two.bin"],
        ),
        (
            ("filter.x.process", "{driver} process --fail two.bin"),
            &["two.bin"],
        ),
        (
            ("filter.x.process", "{driver} process --die two.bin"),
            &["two.bin"],
        ),
        (
            ("filter.x.process", "{driver} process --bad-status two.bin"),
            &["two.bin"],
        ),
        (
            ("filter.x.process", "'/no such program'"),
            &["one.bin", "three.bin", "two.bin"],
        ),
    ] {
        compare(
            How::Tree(checkout::Mode::Safe),
            |format| Repo::new(format, &[driver], HEAD, &target(&files)),
            unfiltered,
        );
    }
}

/// After `abort`, git silently stops converting with that process; gitperoxide reports the
/// files it did not convert.
#[test]
fn files_after_an_abort_are_reported() {
    let files = [
        (File, "one.bin", "one\n"),
        (File, "three.bin", "three\n"),
        (File, "two.bin", "two\n"),
    ];
    compare(
        How::Tree(checkout::Mode::Safe),
        |format| {
            Repo::new(
                format,
                &[(
                    "filter.x.process",
                    "{driver} process --abort three.bin --log {log}",
                )],
                HEAD,
                &target(&files),
            )
        },
        &["three.bin", "two.bin"],
    );
}

/// git writes an empty file, or no file at all, where a delayed file fails or never comes back;
/// gitperoxide writes it unconverted and reports it.
#[test]
fn delayed_files_that_do_not_come_back_are_written_unconverted() {
    for format in Format::ALL {
        let repo = Repo::new(
            format,
            &[(
                "filter.x.process",
                "{driver} process --delay --lose two.bin",
            )],
            HEAD,
            &target(&[(File, "one.bin", "one\n"), (File, "two.bin", "two\n")]),
        );
        let outcome = with_gitperoxide(&repo, How::Switch).expect("checkout");
        assert_eq!(paths(&outcome.unfiltered), ["two.bin"]);
        assert_eq!(repo.read("one.bin"), "smudged\none\n");
        assert_eq!(repo.read("two.bin"), "two\n");

        let repo = Repo::new(
            format,
            &[("filter.x.process", "{driver} process --delay --unknown")],
            HEAD,
            &target(&[
                (File, "one.bin", "one\n"),
                (File, "two.bin", "two\n"),
                (File, "3.bin", "3\n"),
            ]),
        );
        let outcome = with_gitperoxide(&repo, How::Switch).expect("checkout");
        // The first list returns two files and an unknown one; the process is not asked again.
        assert_eq!(paths(&outcome.unfiltered), ["3.bin"]);
    }
}

#[test]
fn failures_of_required_drivers_change_nothing() {
    let files = [
        (File, "one.bin", "one\n"),
        (File, "two.bin", "two\n"),
        (File, "three.bin", "three\n"),
    ];
    for driver in [
        (
            "filter.x.smudge",
            "{driver} single smudge --fail two.bin %f",
        ),
        ("filter.x.smudge", "'/no such program' secret-token"),
        ("filter.x.smudge", ""),
        ("filter.x.process", "{driver} process --fail two.bin"),
        ("filter.x.process", "{driver} process --abort two.bin"),
        ("filter.x.process", "{driver} process --die two.bin"),
        ("filter.x.process", "{driver} process --caps clean"),
        (
            "filter.x.process",
            "{driver} process --delay --lose two.bin",
        ),
    ] {
        for how in ALL {
            for format in Format::ALL {
                let repo = Repo::new(
                    format,
                    &[driver, ("filter.x.required", "true")],
                    HEAD,
                    &target(&files),
                );
                refused(&repo, how, |err| {
                    let message = format!("{err} {:?}", std::error::Error::source(err));
                    assert!(!message.contains("secret-token"), "{message}");
                    matches!(err, checkout::Error::Filter { path, driver, .. }
                        if driver == "x" && (path == "two.bin" || driver_runs_nothing(path.as_ref())))
                });
            }
        }
    }
}

/// Where no command applies, the first file fails.
fn driver_runs_nothing(path: &gix::bstr::BStr) -> bool {
    path == "dir/two.bin" || path == "one.bin" || path == "three.bin"
}

/// Settings that git fails on are refused before any driver runs.
#[test]
fn driver_settings_that_git_fails_on_are_not_supported() {
    for (config, reason) in [
        (
            "[filter \"x\"]\n\tsmudge\n",
            "filter.x.smudge without a value",
        ),
        (
            "[filter \"x\"]\n\tprocess\n",
            "filter.x.process without a value",
        ),
        (
            "[filter \"x\"]\n\tsmudge = cat\n\trequired = 0x1\n",
            "filter.x.required=0x1",
        ),
    ] {
        let repo = Repo::new(
            Format::Sha1,
            &[],
            HEAD,
            &target(&[(File, "one.bin", "one\n")]),
        );
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(repo.path.join(".git/config"))
            .expect("open the configuration");
        std::io::Write::write_all(&mut file, config.as_bytes()).expect("append");
        refused(
            &repo,
            How::Switch,
            |err| matches!(err, checkout::Error::Unsupported(message) if message.contains(reason)),
        );
    }
}

/// A driver that changes the worktree while it runs stops the checkout before anything is
/// changed by it.
#[test]
fn changes_made_while_drivers_run_stop_the_checkout() {
    for (touched, key) in [
        ("a", "filter.x.smudge"),
        ("one.bin", "filter.x.process"),
        ("new", "filter.x.smudge"),
    ] {
        let repo = Repo::new(
            Format::Sha1,
            &[],
            HEAD,
            &target(&[(File, "one.bin", "one\n"), (File, "new", "new\n")]),
        );
        let kind = if key.ends_with("process") {
            "process"
        } else {
            "single smudge"
        };
        let file = git::shell_path(&repo.path.join(touched));
        git::run(
            &repo.path,
            &[
                "config",
                key,
                &format!("{} {kind} --touch '{file}'", program()),
            ],
        );
        let index = std::fs::read(repo.path.join(".git/index")).expect("index");
        let result = with_gitperoxide(&repo, How::Switch);
        assert!(
            matches!(&result, Err(checkout::Error::ChangedMeanwhile { path, .. }) if path == touched),
            "{touched}: {result:?}"
        );
        assert_eq!(
            std::fs::read(repo.path.join(".git/index")).expect("index"),
            index,
            "{touched}"
        );
        assert_eq!(repo.read(touched), "touched\n", "{touched}");
        assert_eq!(
            git::run(&repo.path, &["symbolic-ref", "HEAD"]),
            "refs/heads/main"
        );
    }
}

/// A driver that does not answer is stopped when the checkout is interrupted.
#[test]
fn interrupting_stops_drivers_that_do_not_answer() {
    let shell_wrapped = format!("true; {} process --hang", program());
    for driver in [
        (
            "filter.x.smudge",
            format!("{} single smudge --hang", program()),
        ),
        ("filter.x.process", format!("{} process --hang", program())),
        ("filter.x.process", shell_wrapped),
        (
            "filter.x.process",
            format!("{} process --delay --hang-on list", program()),
        ),
    ] {
        let repo = Repo::new(
            Format::Sha1,
            &[(driver.0, &driver.1)],
            HEAD,
            &target(&[(File, "one.bin", "one\n")]),
        );
        let index = std::fs::read(repo.path.join(".git/index")).expect("index");
        let names = repo.git_dir_names();
        let interrupt = AtomicBool::new(false);
        let started = Instant::now();
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(500));
                interrupt.store(true, Ordering::Relaxed);
            });
            with_gitperoxide_interrupted(&repo, How::Switch, &interrupt)
        });
        assert!(
            matches!(result, Err(checkout::Error::Interrupted)),
            "{driver:?}: {result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{driver:?}: took {:?}",
            started.elapsed()
        );
        assert_eq!(
            std::fs::read(repo.path.join(".git/index")).expect("index"),
            index
        );
        assert_eq!(repo.git_dir_names(), names, "{driver:?}");
        assert_eq!(repo.read("a"), "a\n");
    }
}

/// With Force, a touched file that a driver converts is written again, as git writes it.
#[test]
fn touched_files_are_converted_again_with_force() {
    let files = [(File, "one.bin", "one\n")];
    compare(
        How::Tree(checkout::Mode::Force),
        |format| {
            let repo = Repo::new(
                format,
                &[("filter.x.smudge", "{driver} single smudge --log {log} %f")],
                &target(&files),
                &target(&files),
            );
            // Unchanged, with other metadata than the index records.
            let content = repo.read("one.bin");
            std::thread::sleep(Duration::from_millis(1100));
            repo.write("one.bin", &content);
            std::fs::write(&repo.log, "").expect("empty the log");
            repo
        },
        &[],
    );
}

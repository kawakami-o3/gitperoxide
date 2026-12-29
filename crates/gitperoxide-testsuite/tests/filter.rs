//! Checkouts that run filter drivers (`run_filters(true)`), with the driver in
//! `src/bin/gitperoxide-filter.rs`.
//!
//! Scenarios that succeed run with the git CLI and with gitperoxide, each in a repository made the
//! same way, and compare what the driver was asked (its log), the index, the worktree and the
//! refs. Failures of required drivers check that gitperoxide changed nothing, where git leaves a
//! half-written worktree.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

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

/// A modification time long before any repository of a test is made. Not zero: git takes an
/// index modified at zero as one that makes no entry racy.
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

/// Make every entry of `repo` racy: an index modified before all its files makes `git status`
/// compare the content of each file, through `clean` where a driver converts it, instead of
/// trusting the recorded metadata.
/// Which entries a checkout leaves racy depends on the second it wrote each file and the index.
fn make_all_racy(repo: &Repo) {
    set_mtime(&repo.path.join(".git/index"), past());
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
    compare_logs(how, setup, unfiltered, |_| true)
}

/// [`compare`], with only the lines of git's log that `expected` accepts.
fn compare_logs(
    how: How,
    setup: impl Fn(Format) -> Repo,
    unfiltered: &[&str],
    expected: impl Fn(&str) -> bool,
) -> String {
    let mut logs = Vec::new();
    for format in Format::ALL {
        let git_repo = setup(format);
        let out = with_git(&git_repo, how);
        assert!(
            out.status.success(),
            "{format:?} {how:?}: git failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let git_log: String = git_repo
            .log()
            .lines()
            .filter(|line| expected(line))
            .map(|line| format!("{line}\n"))
            .collect();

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
        cleanable(&repo);
        cleanable(&git_repo);
        make_all_racy(&repo);
        make_all_racy(&git_repo);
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

/// Give every driver of `repo` a single-file `clean` and nothing else, so that `git status`
/// compares the content of racy files, which [`make_all_racy`] makes them all, with the same
/// `clean` in both repositories, whatever driver the scenario set.
fn cleanable(repo: &Repo) {
    let out = git::output(
        &repo.path,
        &[
            "config",
            "--name-only",
            "--get-regexp",
            r"^filter\..*\.(process|smudge|clean)$",
        ],
    );
    let names: std::collections::BTreeSet<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|key| Some(key.strip_prefix("filter.")?.rsplit_once('.')?.0.to_owned()))
        .collect();
    for name in names {
        git::run(
            &repo.path,
            &["config", "--remove-section", &format!("filter.{name}")],
        );
        let clean = format!("{} single clean", program());
        git::run(
            &repo.path,
            &["config", &format!("filter.{name}.clean"), &clean],
        );
    }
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
/// gitperoxide reports them. `one.bin` comes first, so that the log shows what follows: after
/// `error`, the process converts the next file; after it died or broke the protocol, it is
/// started again for the next file, as git starts it.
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
            (
                "filter.x.process",
                "{driver} process --fail one.bin --log {log}",
            ),
            &["one.bin"],
        ),
        (
            (
                "filter.x.process",
                "{driver} process --die one.bin --log {log}",
            ),
            &["one.bin"],
        ),
        (
            (
                "filter.x.process",
                "{driver} process --bad-status one.bin --log {log}",
            ),
            &["one.bin"],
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

/// A process that stops while it returns delayed files has taken their content with it: the
/// files it did not return are written unconverted and reported, not converted from the empty
/// content of a fetch by a process started in its place. git writes them converted from nothing.
#[test]
fn delayed_files_of_a_process_that_stopped_are_written_unconverted() {
    let files = [
        (File, "one.bin", "one\n"),
        (File, "three.bin", "three\n"),
        (File, "two.bin", "two\n"),
    ];
    for format in Format::ALL {
        let repo = Repo::new(
            format,
            &[(
                "filter.x.process",
                "{driver} process --delay --die-fetching three.bin --log {log}",
            )],
            HEAD,
            &target(&files),
        );
        let outcome = with_gitperoxide(&repo, How::Switch).expect("checkout");
        // The first list has `three.bin` and `two.bin`; the process stops on `three.bin`, and
        // `one.bin` is still waiting.
        assert_eq!(
            paths(&outcome.unfiltered),
            ["one.bin", "three.bin", "two.bin"]
        );
        for (_, path, content) in files {
            assert_eq!(repo.read(path), content, "{path}");
        }
        assert_eq!(repo.log().matches("start").count(), 1, "{}", repo.log());
    }
}

/// A process started in place of one that stopped is never asked for what the one before
/// delayed, even where it names such a file: it never received its content.
#[test]
fn delayed_files_are_fetched_only_from_the_process_that_delayed_them() {
    let files = [
        (File, "one.bin", "one\n"),
        (File, "three.bin", "three\n"),
        (File, "two.bin", "two\n"),
    ];
    let repo = Repo::new(
        Format::Sha1,
        &[(
            "filter.x.process",
            "{driver} process --delay --die-delaying one.bin --claim one.bin --log {log}",
        )],
        HEAD,
        &target(&files),
    );
    let outcome = with_gitperoxide(&repo, How::Switch).expect("checkout");
    // `three.bin` meets the process that exited; `two.bin` starts another one, which delays it
    // and names `one.bin` too.
    assert_eq!(paths(&outcome.unfiltered), ["one.bin", "three.bin"]);
    assert_eq!(repo.read("one.bin"), "one\n");
    assert_eq!(repo.read("three.bin"), "three\n");
    assert_eq!(repo.read("two.bin"), "smudged\ntwo\n");
    let log = repo.log();
    assert_eq!(log.matches("start").count(), 2, "{log}");
    let fetched = |path: &str| {
        log.lines()
            .any(|line| line.contains(&format!("pathname={path} ")) && line.ends_with("size=0"))
    };
    assert!(fetched("two.bin") && !fetched("one.bin"), "{log}");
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
        ("filter.x.process", "{driver} process --delay --unknown"),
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
                        if driver == "x"
                            && (path == "two.bin" || driver_runs_nothing(path.as_ref())))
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
    let mut head = HEAD.to_vec();
    head.extend([(File, "gone", "gone\n"), (File, "d/x", "x\n")]);
    let target = target(&[
        (File, "one.bin", "one\n"),
        (File, "new", "new\n"),
        (File, "d", "now a file\n"),
    ]);
    // A file written, written new, removed, and one put into a directory that a file replaces.
    for (touched, key, changed) in [
        ("a", "filter.x.smudge", "a"),
        ("one.bin", "filter.x.process", "one.bin"),
        ("new", "filter.x.smudge", "new"),
        ("gone", "filter.x.process", "gone"),
        ("d/new", "filter.x.smudge", "d"),
    ] {
        let repo = Repo::new(Format::Sha1, &[], &head, &target);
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
            matches!(
                &result,
                Err(checkout::Error::ChangedMeanwhile { path, .. }) if path == changed
            ),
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

/// A driver that does not answer is stopped when the checkout is interrupted: the checkout
/// returns within a second of the interrupt and changes nothing. A driver whose command is a
/// program with arguments is started without a shell, and is the process that is killed. A
/// driver that a shell script starts as a child of its own is left running until it next uses
/// its input or output.
#[test]
fn interrupting_stops_drivers_that_do_not_answer() {
    let pids = tempfile::tempdir().expect("create temporary directory");
    let pid_file = pids.path().join("pids");
    let pid = format!("--pid '{}'", git::shell_path(&pid_file));
    let program = program();
    let drivers = [
        (
            "filter.x.smudge",
            format!("{program} single smudge --hang {pid}"),
            true,
        ),
        (
            "filter.x.process",
            format!("{program} process --hang {pid}"),
            true,
        ),
        (
            "filter.x.process",
            format!("true; {program} process --hang {pid}"),
            false,
        ),
        (
            "filter.x.process",
            format!("{program} process --delay --hang-on list {pid}"),
            true,
        ),
        // Answers, and then does not exit, which the end of the checkout waits for.
        (
            "filter.x.process",
            format!("{program} process --linger {pid}"),
            true,
        ),
    ];
    #[cfg_attr(not(unix), allow(unused_variables))]
    for (key, command, killed) in drivers {
        let driver = (key, command);
        std::fs::write(&pid_file, "").expect("empty the pid file");
        let repo = Repo::new(
            Format::Sha1,
            &[(driver.0, &driver.1)],
            HEAD,
            &target(&[(File, "one.bin", "one\n")]),
        );
        let index = std::fs::read(repo.path.join(".git/index")).expect("index");
        let names = repo.git_dir_names();
        let interrupt = AtomicBool::new(false);
        let mut interrupted = None;
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(500));
                interrupted = Some(Instant::now());
                interrupt.store(true, Ordering::Relaxed);
            });
            with_gitperoxide_interrupted(&repo, How::Switch, &interrupt)
        });
        let waited = interrupted.expect("interrupted").elapsed();
        assert!(
            matches!(result, Err(checkout::Error::Interrupted)),
            "{driver:?}: {result:?}"
        );
        assert!(
            waited < Duration::from_secs(1),
            "{driver:?}: took {waited:?}"
        );
        assert_eq!(
            std::fs::read(repo.path.join(".git/index")).expect("index"),
            index
        );
        assert_eq!(repo.git_dir_names(), names, "{driver:?}");
        assert_eq!(repo.read("a"), "a\n");
        let started = std::fs::read_to_string(&pid_file).expect("read the pid file");
        assert!(!started.is_empty(), "{driver:?}: no driver started");
        #[cfg(unix)]
        for pid in started.lines().filter(|_| killed) {
            let alive = std::process::Command::new("kill")
                .args(["-0", pid])
                .stderr(std::process::Stdio::null())
                .status()
                .expect("run kill")
                .success();
            assert!(!alive, "{driver:?}: the driver {pid} is still running");
        }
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

const BOTH: [(&str, &str); 2] = [
    ("filter.x.smudge", "{driver} single smudge --log {log} %f"),
    ("filter.x.clean", "{driver} single clean --log {log} %f"),
];
const PROCESS: [(&str, &str); 1] = [("filter.x.process", "{driver} process --log {log}")];

/// Right after a checkout that ran the driver, as after a clone, the files differ from their
/// blobs until `clean` converts them; another checkout finds them unchanged, as git does. git
/// also cleans `two.bin`, which the target keeps, where its metadata does not show it unchanged;
/// gitperoxide runs no driver whose result changes nothing.
#[test]
fn converted_files_are_unchanged_once_cleaned() {
    let head = target(&[(File, "one.bin", "one\n"), (File, "two.bin", "two\n")]);
    let changed = target(&[
        (File, "one.bin", "one changed\n"),
        (File, "two.bin", "two\n"),
    ]);
    for config in [&BOTH[..], &PROCESS] {
        for how in [How::Tree(checkout::Mode::Safe), How::Switch, How::Detach] {
            for racy in [true, false] {
                compare_logs(
                    how,
                    |format| {
                        let repo = Repo::new(format, config, &head, &changed);
                        let modified = |path: &str| {
                            std::fs::metadata(repo.path.join(path))
                                .and_then(|metadata| metadata.modified())
                                .expect("modification time")
                        };
                        let index = repo.path.join(".git/index");
                        let tracked = git::run(&repo.path, &["ls-files"]);
                        let times = tracked.lines().map(modified);
                        if racy {
                            // Racy, as an index written in the same second as the files makes
                            // them, which a busy machine may not do in both repositories.
                            set_mtime(&index, times.min().expect("tracked files"));
                        } else {
                            // Not racy, whatever the second: the metadata shows the files
                            // unchanged. Times are compared in whole seconds unless configured.
                            let latest = times.max().expect("tracked files");
                            set_mtime(&index, latest + Duration::from_secs(2));
                        }
                        repo
                    },
                    &[],
                    |line| !(line.starts_with("clean") && line.contains("two.bin")),
                );
            }
        }
    }
}

/// A file that `clean` makes the blob of is unchanged, as with git, even if it has another size
/// than the index records. git compares one marked assume-unchanged by its metadata alone, and
/// refuses it with Force too.
#[test]
fn files_of_another_size_are_unchanged_once_cleaned() {
    let head = target(&[(File, "one.bin", "one\n")]);
    let changed = target(&[(File, "one.bin", "one changed\n")]);
    for config in [&BOTH[..], &PROCESS] {
        let edited = |format| {
            let repo = Repo::new(format, config, &head, &changed);
            repo.write("one.bin", "one\n");
            repo
        };
        for how in [How::Switch, How::Detach] {
            compare(how, edited, &[]);
        }
        for how in [
            How::Tree(checkout::Mode::Safe),
            How::Tree(checkout::Mode::Force),
            How::Switch,
        ] {
            let assumed = || {
                let repo = edited(Format::Sha1);
                git::run(
                    &repo.path,
                    &["update-index", "--assume-unchanged", "one.bin"],
                );
                repo
            };
            let out = with_git(&assumed(), how);
            assert!(!out.status.success(), "{how:?}: git succeeded");
            let result = with_gitperoxide(&assumed(), how);
            assert!(
                matches!(result, Err(checkout::Error::LocalChanges(_))),
                "{how:?}: {result:?}"
            );
        }
    }
}

/// A converted file that was changed is a local change, as with git: in its content, at the
/// same size or not, or only in its executable bit.
#[test]
fn changed_converted_files_are_local_changes() {
    let head = target(&[(File, "one.bin", "one\n")]);
    let changed = target(&[(File, "one.bin", "one changed\n")]);
    type Change = Box<dyn Fn(&Repo)>;
    let mut changes: Vec<(&str, Change)> = vec![
        (
            "same size",
            Box::new(|repo: &Repo| repo.write("one.bin", "smudged\nOne\n")),
        ),
        (
            "other size",
            Box::new(|repo: &Repo| repo.write("one.bin", "smudged\nother\n")),
        ),
    ];
    if cfg!(unix) {
        changes.push((
            "executable",
            Box::new(|repo: &Repo| {
                let out = std::process::Command::new("chmod")
                    .arg("+x")
                    .arg(repo.path.join("one.bin"))
                    .output()
                    .expect("chmod");
                assert!(out.status.success());
            }),
        ));
    }
    for config in [&BOTH[..], &PROCESS] {
        for (what, change) in &changes {
            for how in [How::Tree(checkout::Mode::Safe), How::Switch] {
                let git_repo = Repo::new(Format::Sha1, config, &head, &changed);
                change(&git_repo);
                let out = with_git(&git_repo, how);
                let repo = Repo::new(Format::Sha1, config, &head, &changed);
                change(&repo);
                let result = with_gitperoxide(&repo, how);
                assert!(!out.status.success(), "{what} {how:?}: git succeeded");
                assert!(
                    matches!(result, Err(checkout::Error::LocalChanges(_))),
                    "{what} {how:?}: {result:?}"
                );
            }
        }
    }
}

/// git opens a file before it runs `clean`, and takes one that it cannot open for changed.
#[cfg(unix)]
#[test]
fn converted_files_that_cannot_be_read_are_local_changes() {
    use std::os::unix::fs::PermissionsExt;

    let head = target(&[(File, "one.bin", "one\n")]);
    let changed = target(&[(File, "one.bin", "one changed\n")]);
    for config in [&BOTH[..], &PROCESS] {
        let setup = || {
            let repo = Repo::new(Format::Sha1, config, &head, &changed);
            repo.write("one.bin", "one\n");
            let path = repo.path.join("one.bin");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
            repo
        };
        let git_repo = setup();
        if std::fs::read(git_repo.path.join("one.bin")).is_ok() {
            // This user may read every file.
            return;
        }
        let out = with_git(&git_repo, How::Switch);
        assert_eq!(out.status.code(), Some(1), "git refuses");
        let result = with_gitperoxide(&setup(), How::Switch);
        assert!(
            matches!(result, Err(checkout::Error::LocalChanges(_))),
            "{result:?}"
        );
    }
}

/// A required `clean` that fails stops the checkout where its result counts, and only there:
/// `git switch` also stops for a file it keeps.
#[test]
fn failures_of_required_clean_stop_only_where_they_count() {
    let head = target(&[(File, "one.bin", "one\n")]);
    for (target_files, stops) in [
        (&[(File, "one.bin", "one changed\n")][..], true),
        (&[(File, "one.bin", "one\n")][..], false),
    ] {
        for config in [
            &[
                ("filter.x.smudge", "{driver} single smudge"),
                ("filter.x.clean", "{driver} single clean --fail '*'"),
                ("filter.x.required", "true"),
            ][..],
            &[
                ("filter.x.process", "{driver} process --caps smudge"),
                ("filter.x.required", "true"),
            ],
        ] {
            let repo = Repo::new(Format::Sha1, config, &head, &target(target_files));
            if stops {
                let failed = |err: &checkout::Error| match err {
                    checkout::Error::Filter { path, .. } => path == "one.bin",
                    _ => false,
                };
                refused(&repo, How::Switch, failed);
                repo.write("one.bin", "of another size\n");
                refused(&repo, How::Switch, failed);
            } else {
                with_gitperoxide(&repo, How::Switch).expect("the file is kept");
                assert_eq!(repo.read("one.bin"), "smudged\none\n");
            }
        }
    }
}

/// Without `run_filters`, no driver starts, and the checkout is refused as before.
#[test]
fn drivers_do_not_start_unless_allowed() {
    let repo = Repo::new(
        Format::Sha1,
        &[("filter.x.process", "{driver} process --log {log}")],
        HEAD,
        &target(&[(File, "one.bin", "one\n")]),
    );
    let opened = gix::open_opts(&repo.path, gix::open::Options::isolated()).expect("open");
    let result = prepare(&opened, &repo.target_commit, How::Switch)
        .execute(&mut gix::progress::Discard, &AtomicBool::new(false));
    assert!(
        matches!(result, Err(checkout::Error::Unsupported(_))),
        "{result:?}"
    );
    assert_eq!(repo.log(), "");
}

/// A checkout that changes what `git-lfs` reads from `.lfsconfig` is refused while the driver
/// `lfs` converts files: git writes `.lfsconfig` before the files after it, gitperoxide converts
/// them all first.
#[test]
fn changes_to_lfsconfig_are_refused_while_lfs_converts() {
    let attributes = "*.bin filter=lfs\n";
    let entries = |config: Option<&'static str>, bin: &'static str| {
        let mut entries = vec![(File, ".gitattributes", attributes), (File, "one.bin", bin)];
        entries.extend(config.map(|config| (File, ".lfsconfig", config)));
        entries
    };
    let lfs = [("filter.lfs.process", "{driver} process")];
    let refused_with = |why: &str| {
        let why = why.to_owned();
        move |err: &checkout::Error| unsupported_for(err, &why)
    };
    for (what, head, target, refuse) in [
        (
            "added",
            entries(None, "1\n"),
            entries(Some("[lfs]\n\turl = a\n"), "2\n"),
            true,
        ),
        (
            "changed",
            entries(Some("[lfs]\n\turl = a\n"), "1\n"),
            entries(Some("[lfs]\n\turl = b\n"), "2\n"),
            true,
        ),
        (
            "line endings only",
            entries(Some("[lfs]\n\turl = a\n"), "1\n"),
            entries(Some("[lfs]\r\n\turl = a\r\n"), "2\n"),
            false,
        ),
        (
            "removed",
            entries(Some("[lfs]\n\turl = a\n"), "1\n"),
            entries(None, "2\n"),
            false,
        ),
        (
            "kept",
            entries(Some("[lfs]\n\turl = a\n"), "1\n"),
            entries(Some("[lfs]\n\turl = a\n"), "2\n"),
            false,
        ),
    ] {
        let repo = Repo::new(Format::Sha1, &lfs, &head, &target);
        if refuse {
            refused(&repo, How::Switch, refused_with("a change to '.lfsconfig'"));
        } else {
            with_gitperoxide(&repo, How::Switch).unwrap_or_else(|err| panic!("{what}: {err:?}"));
        }
    }

    // A local change that the checkout keeps is read alike by git and gitperoxide; one that it
    // overwrites is a local change.
    let repo = Repo::new(
        Format::Sha1,
        &lfs,
        &entries(Some("[lfs]\n\turl = a\n"), "1\n"),
        &entries(Some("[lfs]\n\turl = a\n"), "2\n"),
    );
    repo.write(".lfsconfig", "[lfs]\n\turl = local\n");
    with_gitperoxide(&repo, How::Switch).expect("kept with its local change");

    // With `core.autocrlf`, the worktree's `.lfsconfig` has CRLF where its blob has LF: removing
    // it changes nothing that `git-lfs` reads.
    let repo = Repo::new(
        Format::Sha1,
        &[lfs[0], ("core.autocrlf", "true")],
        &entries(Some("[lfs]\n\turl = a\n"), "1\n"),
        &entries(None, "2\n"),
    );
    assert_eq!(repo.read(".lfsconfig"), "[lfs]\r\n\turl = a\r\n");
    with_gitperoxide(&repo, How::Switch).expect("the same once line endings are ignored");

    // Another case, which `git-lfs` reads on a filesystem that ignores case.
    let mut target = entries(None, "2\n");
    target.push((File, ".LFSCONFIG", "[lfs]\n\turl = a\n"));
    let repo = Repo::new(Format::Sha1, &lfs, &entries(None, "1\n"), &target);
    refused(&repo, How::Switch, refused_with("another case"));

    // Not for other drivers.
    let repo = Repo::new(
        Format::Sha1,
        &[
            ("filter.lfs.process", "{driver} process"),
            ("filter.x.process", "{driver} process"),
        ],
        &[
            (File, ".gitattributes", "*.bin filter=x\n"),
            (File, "one.bin", "1\n"),
        ],
        &[
            (File, ".gitattributes", "*.bin filter=x\n"),
            (File, "one.bin", "2\n"),
            (File, ".lfsconfig", "[lfs]\n\turl = a\n"),
        ],
    );
    with_gitperoxide(&repo, How::Switch).expect("no file of the driver 'lfs'");
}

/// Whether `err` is [`checkout::Error::Unsupported`] with `why` in its message.
fn unsupported_for(err: &checkout::Error, why: &str) -> bool {
    matches!(err, checkout::Error::Unsupported(message) if message.contains(why))
}

#[cfg(unix)]
#[test]
fn symbolic_links_as_lfsconfig_are_refused_while_lfs_converts() {
    let repo = Repo::new(
        Format::Sha1,
        &[("filter.lfs.process", "{driver} process")],
        &[
            (File, ".gitattributes", "*.bin filter=lfs\n"),
            (File, "one.bin", "1\n"),
        ],
        &[
            (File, ".gitattributes", "*.bin filter=lfs\n"),
            (File, "one.bin", "2\n"),
            (EntryKind::Symlink, ".lfsconfig", "elsewhere"),
        ],
    );
    refused(&repo, How::Switch, |err| {
        matches!(
            err,
            checkout::Error::Unsupported(message) if message.contains("symbolic link")
        )
    });
}

/// A server with `srv.git`, whose `main` has `.bin` files that the driver `x` converts, and whose
/// `HEAD` points to `main`, or with `detached`, to a child of its commit that no branch has.
struct Served {
    dir: tempfile::TempDir,
    server: gitperoxide_testsuite::server::Server,
}

impl Served {
    fn new(format: Format, detached: bool) -> Served {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let srv = dir.path().join("root/srv.git");
        git::init(&srv, format, true);
        let tree = git::tree(&srv, &target(FILES));
        let commit = git::commit_tree(&srv, &tree, &[], "main");
        git::run(&srv, &["update-ref", "refs/heads/main", &commit]);
        if detached {
            // A commit that no branch has, so that the clone does not take `main` for it.
            let commit = git::commit_tree(&srv, &tree, &[&commit], "detached");
            std::fs::write(srv.join("HEAD"), format!("{commit}\n")).expect("write HEAD");
        }
        let server = gitperoxide_testsuite::server::Server::start(&dir.path().join("root"));
        Served { dir, server }
    }

    fn url(&self) -> String {
        self.server.url("srv.git")
    }

    /// The driver as a setting of the user, logging to `log`.
    fn driver(&self, log: &str, options: &str) -> (String, String) {
        let log = git::shell_path(&self.dir.path().join(log));
        (
            "filter.x.process".to_owned(),
            format!("{} process {options} --log '{log}'", program()),
        )
    }

    fn log(&self, log: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(log)).unwrap_or_default()
    }
}

#[test]
fn clones_run_drivers_as_git_does() {
    use gitperoxide_testsuite::clone::{clone, git_clone};

    for (format, options, detached) in [
        (Format::Sha1, "", false),
        (Format::Sha256, "", false),
        (Format::Sha1, "--delay", false),
        (Format::Sha1, "", true),
    ] {
        {
            let served = Served::new(format, detached);
            let (key, value) = served.driver("git-log", options);
            let out = git_clone(served.dir.path(), &[(&key, &value)], &served.url(), "git");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );

            let (key, value) = served.driver("own-log", options);
            let directory = served.dir.path().join("own");
            let outcome = clone(&served.url(), &directory, &[(&key, &value)], |prepare| {
                prepare.run_filters(true)
            })
            .expect("clone");
            assert!(
                outcome
                    .checkout
                    .is_some_and(|checkout| checkout.unfiltered.is_empty())
            );
            let log = served.log("own-log");
            // As git, which sends no `ref` where `HEAD` is detached.
            assert_eq!(
                log.contains("ref=refs/heads/main treeish="),
                !detached,
                "{log}"
            );
            assert!(log.contains("treeish="), "{log}");
            assert_eq!(log, served.log("git-log"), "{format:?} {options}");
            // So that `git status` compares racy files as the user's git does.
            for clone in [&directory, &served.dir.path().join("git")] {
                let driver = format!("{} process", program());
                git::run(clone, &["config", "filter.x.process", &driver]);
            }
            assert_eq!(
                Snapshot::take(&directory),
                Snapshot::take(&served.dir.path().join("git")),
                "{format:?} {options}"
            );
        }
    }
}

/// A required driver that fails leaves a clone without files, which a checkout in Force makes
/// once the driver works.
#[test]
fn clones_whose_driver_fails_can_be_checked_out_again() {
    use gitperoxide::clone::Error;
    use gitperoxide_testsuite::clone::{clone, options};

    let served = Served::new(Format::Sha1, false);
    let (key, value) = served.driver("log", "--fail dir/two.bin");
    let directory = served.dir.path().join("own");
    let settings = [
        (key.as_str(), value.as_str()),
        ("filter.x.required", "true"),
    ];
    let err = clone(&served.url(), &directory, &settings, |prepare| {
        prepare.run_filters(true)
    })
    .expect_err("the driver fails");
    assert!(
        matches!(
            &err,
            Error::Checkout {
                source: checkout::Error::Filter { path, .. },
                ..
            } if path == "dir/two.bin"
        ),
        "{err:?}"
    );
    let files: Vec<_> = std::fs::read_dir(&directory)
        .expect("the clone is left")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(files, [".git"]);

    let (key, value) = served.driver("log", "");
    let settings = [
        (key.as_str(), value.as_str()),
        ("filter.x.required", "true"),
    ];
    let repo = gix::open_opts(&directory, options(&settings)).expect("open");
    let head = repo.head_id().expect("HEAD").detach();
    checkout::tree(&repo, head, checkout::Mode::Force)
        .run_filters(true)
        .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
        .expect("checkout");
    assert_eq!(
        std::fs::read_to_string(directory.join("dir/two.bin")).expect("read"),
        "smudged\ntwo\n"
    );
}

/// With the real `git-lfs`, where it is installed: a pointer whose object is in
/// `.git/lfs/objects` becomes the object, as with git. No server is reached: `lfs.url` is a
/// closed port, and `git-lfs` runs without the user's configuration.
#[test]
fn git_lfs_converts_pointers_to_the_objects_it_has() {
    let installed = std::process::Command::new("git-lfs")
        .arg("version")
        .output()
        .is_ok_and(|out| out.status.success());
    if !installed {
        eprintln!("skipped: git-lfs is not installed");
        return;
    }
    let home = tempfile::tempdir().expect("create temporary directory");
    let global = home.path().join("config");
    std::fs::write(&global, "").expect("write the configuration");
    let content = "large content\n";
    let file = home.path().join("large");
    std::fs::write(&file, content).expect("write");
    let isolated = format!(
        "env HOME='{home}' XDG_CONFIG_HOME='{home}' GIT_CONFIG_NOSYSTEM=1 \
         GIT_CONFIG_GLOBAL='{global}' GIT_TERMINAL_PROMPT=0 git-lfs",
        home = git::shell_path(home.path()),
        global = git::shell_path(&global),
    );
    let mut pointer = std::process::Command::new("git-lfs");
    git::isolate(&mut pointer);
    let out = pointer
        .env("HOME", home.path())
        .arg("pointer")
        .arg(format!("--file={}", file.display()))
        .output()
        .expect("run git-lfs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pointer = String::from_utf8(out.stdout).expect("UTF-8");
    let oid = pointer
        .lines()
        .find_map(|line| line.strip_prefix("oid sha256:"))
        .expect("an oid")
        .to_owned();

    let attributes = "*.bin filter=lfs diff=lfs merge=lfs -text\n";
    let driver = format!("{isolated} filter-process");
    let config = [
        ("filter.lfs.process", driver.as_str()),
        ("filter.lfs.required", "true"),
        ("lfs.url", "http://127.0.0.1:9/"),
    ];
    let head = [(File, ".gitattributes", attributes)];
    let target = [
        (File, ".gitattributes", attributes),
        (File, "large.bin", pointer.as_str()),
    ];
    let setup = || {
        let repo = Repo::new(Format::Sha1, &config, &head, &target);
        let objects = repo
            .path
            .join(".git/lfs/objects")
            .join(&oid[..2])
            .join(&oid[2..4]);
        std::fs::create_dir_all(&objects).expect("create the object directory");
        std::fs::write(objects.join(&oid), content).expect("write the object");
        repo
    };
    for how in [How::Switch, How::Tree(checkout::Mode::Safe)] {
        let git_repo = setup();
        let out = with_git(&git_repo, how);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let repo = setup();
        let outcome = with_gitperoxide(&repo, how).expect("checkout");
        assert!(outcome.unfiltered.is_empty());
        assert_eq!(repo.read("large.bin"), content);
        assert_eq!(
            Snapshot::take(&repo.path),
            Snapshot::take(&git_repo.path),
            "{how:?}"
        );
    }
}

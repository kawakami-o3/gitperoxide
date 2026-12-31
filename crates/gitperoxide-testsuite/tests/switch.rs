//! Scenarios of `checkout::switch` and `checkout::detach`, compared with `git switch` and
//! `git switch --detach` (`--force` for `Mode::Force`).
//!
//! Each scenario is built once per implementation from the same steps, and both runs get the
//! same environment: the committer of `git::isolate`, `GIT_COMMITTER_DATE` in the form
//! `@<seconds> <offset>`, no `GIT_REFLOG_ACTION` and no `EMAIL`, unless the scenario says
//! otherwise. git is given the short name of a branch and the full id of a commit. Where both
//! succeed, the index, the worktree, `HEAD`, the refs, the status, the reflogs and the files of
//! the git directory are compared. Where one refuses, it must have changed none of them, nor the
//! bytes of the index. Where gitperoxide deliberately differs from git, the scenario states both
//! outcomes.

use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

#[cfg(unix)]
use gitperoxide::gix::bstr::ByteSlice;
#[cfg(unix)]
use gitperoxide::{checkout, gix};

use gitperoxide_testsuite::driver::{CheckoutResult, Mode, Refusal};
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::local_changes;
use gitperoxide_testsuite::snapshot::{self, Snapshot};
use gitperoxide_testsuite::switch::{Env, GitSwitch, GitperoxideSwitch, Op, SwitchDriver};

const HELPER: &str = env!("CARGO_BIN_EXE_gitperoxide-switch");

/// Builds the repository of a scenario.
type Setup = dyn Fn(Format) -> Repo;

/// Gives what to move `HEAD` to in the repository of a scenario.
type MakeOp = dyn Fn(&Repo) -> Op;

/// A repository to switch in.
struct Repo {
    _dir: Option<tempfile::TempDir>,
    _scenario: Option<local_changes::Repo>,
    /// The directory all of the scenario is in.
    root: PathBuf,
    /// The worktree to switch in.
    path: PathBuf,
}

impl Repo {
    fn git(&self, args: &[&str]) -> String {
        git::run(&self.path, args)
    }

    /// Run git in `dir` below the root.
    fn git_in(&self, dir: &str, args: &[&str]) -> String {
        git::run(&self.root.join(dir), args)
    }

    fn rev(&self, rev: &str) -> String {
        self.git(&["rev-parse", rev])
    }

    /// Write `content` to `path` relative to the worktree, creating directories.
    fn write(&self, path: &str, content: &str) {
        let file = self.path.join(path);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("create directories");
        std::fs::write(file, content).expect("write file");
    }

    /// The git directory of the worktree.
    fn git_dir(&self) -> PathBuf {
        PathBuf::from(self.git(&["rev-parse", "--absolute-git-dir"]))
    }

    /// The common git directory.
    fn common_dir(&self) -> PathBuf {
        let dir = PathBuf::from(self.git(&["rev-parse", "--git-common-dir"]));
        if dir.is_absolute() {
            dir
        } else {
            self.path.join(dir)
        }
    }

    /// Write `content` to `name` in the git directory of the worktree.
    fn write_git_file(&self, name: &str, content: &str) {
        let file = self.git_dir().join(name);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("create directories");
        std::fs::write(file, content).expect("write file");
    }

    /// Append `text` to the configuration of the repository.
    fn append_config(&self, text: &str) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(self.common_dir().join("config"))
            .expect("open the configuration");
        file.write_all(text.as_bytes())
            .expect("write the configuration");
    }

    fn index_path(&self) -> PathBuf {
        if let Some(dir) = git::own_git_dir(&self.path) {
            return dir.join("index");
        }
        let path = PathBuf::from(self.git(&["rev-parse", "--git-path", "index"]));
        if path.is_absolute() {
            path
        } else {
            self.path.join(path)
        }
    }
}

/// A repository at `main` (`a` and `b`) with the branch `feature` (`a` changed, `f` added), both
/// with a reflog, and `HEAD` at `main`.
fn basic(format: Format) -> Repo {
    basic_configured(format, &[])
}

/// [`basic`] with `config` (key and value pairs) set after `git init`.
fn basic_configured(format: Format, config: &[(&str, &str)]) -> Repo {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let root = dir
        .path()
        .canonicalize()
        .expect("canonical temporary directory");
    let path = root.join("repo");
    git::init(&path, format, false);
    for (key, value) in config {
        git::run(&path, &["config", key, value]);
    }
    let repo = Repo {
        _dir: Some(dir),
        _scenario: None,
        root,
        path,
    };
    repo.write("a", "1\n");
    repo.write("b", "1\n");
    repo.git(&["add", "a", "b"]);
    repo.git(&["commit", "--quiet", "-m", "c1"]);
    repo.git(&["switch", "--quiet", "-c", "feature"]);
    repo.write("a", "2\n");
    repo.write("f", "f\n");
    repo.git(&["add", "a", "f"]);
    repo.git(&["commit", "--quiet", "-m", "c2"]);
    repo.git(&["switch", "--quiet", "main"]);
    repo
}

fn switch(name: &str) -> impl Fn(&Repo) -> Op {
    let name = format!("refs/heads/{name}");
    move |_| Op::Switch(name.clone())
}

fn detach(rev: &'static str) -> impl Fn(&Repo) -> Op {
    move |repo| Op::Detach(repo.rev(rev))
}

/// What a run changes, as compared between implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    snapshot: Snapshot,
    git_dir: snapshot::GitDir,
}

impl State {
    fn take(repo: &Repo) -> State {
        State {
            snapshot: Snapshot::take(&repo.path),
            git_dir: snapshot::git_dir(&repo.path),
        }
    }
}

struct Run {
    result: CheckoutResult,
    before: State,
    after: State,
    index_before: Option<Vec<u8>>,
    index_after: Option<Vec<u8>>,
    stat_mismatches: Vec<String>,
}

impl Run {
    /// Check that nothing changed.
    fn unchanged(&self, context: &str) {
        assert_eq!(
            self.index_after, self.index_before,
            "{context}: the index changed"
        );
        assert_eq!(self.after, self.before, "{context}: the repository changed");
    }
}

/// Run `op` with `driver` in a repository made by `setup`.
fn run(
    driver: &dyn SwitchDriver,
    setup: &dyn Fn(Format) -> Repo,
    op: &dyn Fn(&Repo) -> Op,
    format: Format,
    mode: Mode,
    env: Env<'_>,
) -> Run {
    let repo = setup(format);
    let op = op(&repo);
    let index_path = repo.index_path();
    let index_before = std::fs::read(&index_path).ok();
    let before = State::take(&repo);
    let result = normalize(&repo, driver.switch(&repo.path, &op, mode, env));
    let index_after = std::fs::read(&index_path).ok();
    let after = State::take(&repo);
    // The paths only: the metadata of the files differs between the runs.
    let stat_mismatches = match result {
        CheckoutResult::Ok { .. } => snapshot::stat_mismatches(&repo.path)
            .into_iter()
            .map(|line| line.split(':').next().unwrap_or_default().to_owned())
            .collect(),
        _ => Vec::new(),
    };
    make_writable(&repo.root);
    Run {
        result,
        before,
        after,
        index_before,
        index_after,
        stat_mismatches,
    }
}

/// Make the results of both implementations comparable: messages of other errors are dropped,
/// the paths of worktrees are made relative to the root of the scenario, and the local changes
/// that git reports with one message (changes in the worktree and staged changes) get one kind,
/// sorted by path.
fn normalize(repo: &Repo, result: CheckoutResult) -> CheckoutResult {
    match result {
        CheckoutResult::Error(_) => CheckoutResult::Error(String::new()),
        CheckoutResult::BranchInUse(path) => {
            // The worktree may be gone; its parent is not.
            let canonical = |path: &Path| path.canonicalize().ok();
            let path = canonical(&path)
                .or_else(|| Some(canonical(path.parent()?)?.join(path.file_name()?)))
                .unwrap_or(path);
            let relative = path.strip_prefix(&repo.root).unwrap_or(&path).to_owned();
            CheckoutResult::BranchInUse(relative)
        }
        CheckoutResult::LocalChanges(changes) => {
            let mut changes: Vec<(Refusal, String)> = changes
                .into_iter()
                .map(|(kind, path)| match kind {
                    Refusal::WouldOverwrite => (Refusal::NotUpToDate, path),
                    kind => (kind, path),
                })
                .collect();
            changes.sort_by(|a, b| a.1.cmp(&b.1));
            CheckoutResult::LocalChanges(changes)
        }
        other => other,
    }
}

/// Make every directory below `root` writable again, so that the temporary directory can be
/// removed after scenarios that made some read-only.
fn make_writable(root: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut pending = vec![root.to_owned()];
        while let Some(dir) = pending.pop() {
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755));
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    pending.push(entry.path());
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = root;
}

/// What to expect of git and gitperoxide in one mode.
#[derive(Clone)]
enum Expect {
    /// Both have this result, and leave the same state behind.
    Both(CheckoutResult),
    /// An intended difference: git has the first result, gitperoxide the second. gitperoxide
    /// refuses where git does not, or writes less than git.
    Differ(CheckoutResult, CheckoutResult),
}

use Expect::{Both, Differ};

fn ok() -> CheckoutResult {
    CheckoutResult::Ok {
        not_removed: Vec::new(),
    }
}

fn both_ok() -> Expect {
    Both(ok())
}

fn unsupported() -> CheckoutResult {
    CheckoutResult::Unsupported(String::new())
}

fn refused(kind: Refusal, path: &str) -> CheckoutResult {
    CheckoutResult::LocalChanges(vec![(kind, path.to_owned())])
}

fn in_progress(word: &str) -> CheckoutResult {
    CheckoutResult::InProgress(word.to_owned())
}

fn in_use(worktree: &str) -> CheckoutResult {
    CheckoutResult::BranchInUse(PathBuf::from(worktree))
}

/// Whether `result` is a refusal before anything changed.
fn is_refusal(result: &CheckoutResult) -> bool {
    !matches!(
        result,
        CheckoutResult::Ok { .. }
            | CheckoutResult::WriteFailed { .. }
            | CheckoutResult::HeadNotUpdated
            | CheckoutResult::Error(_)
    )
}

/// `result` with the message of `Unsupported` dropped, unless it is to be compared.
fn without_message(result: &CheckoutResult) -> CheckoutResult {
    match result {
        CheckoutResult::Unsupported(_) => unsupported(),
        other => other.clone(),
    }
}

/// Run `op` in repositories made by `setup` with git and gitperoxide, in both object formats,
/// and check `safe` and `force`.
fn check(
    setup: impl Fn(Format) -> Repo,
    op: impl Fn(&Repo) -> Op,
    env: Env<'_>,
    safe: Expect,
    force: Expect,
) {
    let helper = GitperoxideSwitch {
        helper: Path::new(HELPER),
    };
    for format in Format::ALL {
        for (mode, expect) in [(Mode::Safe, &safe), (Mode::Force, &force)] {
            let context = format!("{format:?} {mode:?}");
            let git = run(&GitSwitch, &setup, &op, format, mode, env);
            let ours = run(&helper, &setup, &op, format, mode, env);
            let (expected_git, expected_ours) = match expect {
                Both(result) => (result, result),
                Differ(git, ours) => (git, ours),
            };
            assert_eq!(&git.result, expected_git, "{context}: git");
            assert_eq!(
                &without_message(&ours.result),
                expected_ours,
                "{context}: gitperoxide, {:?}",
                ours.result
            );
            match expect {
                // Where both changed something, they changed the same.
                Both(result) if !is_refusal(result) => {
                    assert_eq!(ours.after, git.after, "{context}: the states differ");
                    assert_eq!(
                        ours.stat_mismatches, git.stat_mismatches,
                        "{context}: index entries whose metadata does not match the file"
                    );
                }
                _ => {
                    if is_refusal(&ours.result) {
                        ours.unchanged(&format!("{context} gitperoxide"));
                    }
                    if is_refusal(&git.result) {
                        git.unchanged(&format!("{context} git"));
                    }
                }
            }
        }
    }
}

/// [`check`] with the same expectation for both modes.
fn check_both_modes(
    setup: impl Fn(Format) -> Repo,
    op: impl Fn(&Repo) -> Op,
    env: Env<'_>,
    expect: impl Fn() -> Expect,
) {
    check(setup, op, env, expect(), expect());
}

// Basics.

#[test]
fn branch_to_another_branch() {
    check_both_modes(basic, switch("feature"), &[], both_ok);
}

#[test]
fn branch_to_the_same_branch_keeps_or_discards_changes() {
    let setup = |format| {
        let repo = basic(format);
        repo.write("a", "changed\n");
        repo.write("untracked", "u\n");
        repo
    };
    check(setup, switch("main"), &[], both_ok(), both_ok());
}

#[test]
fn branch_to_another_branch_at_the_same_commit() {
    let setup = |format| {
        let repo = basic(format);
        repo.git(&["branch", "same"]);
        repo
    };
    check_both_modes(setup, switch("same"), &[], both_ok);
}

#[test]
fn branch_to_a_detached_head() {
    check_both_modes(basic, detach("feature"), &[], both_ok);
    check_both_modes(basic, detach("main"), &[], both_ok);
}

fn detached(format: Format) -> Repo {
    let repo = basic(format);
    repo.git(&["switch", "--quiet", "--detach", "main"]);
    repo
}

#[test]
fn detached_head_to_another_commit_and_to_a_branch() {
    check_both_modes(detached, detach("feature"), &[], both_ok);
    check_both_modes(detached, switch("main"), &[], both_ok);
    check_both_modes(detached, switch("feature"), &[], both_ok);
}

/// Neither `HEAD` nor its reflog is written, but the index and the worktree are checked out.
#[test]
fn detached_head_to_the_same_commit_writes_no_head() {
    let setup = |format| {
        let repo = detached(format);
        repo.write("a", "changed\n");
        repo
    };
    check(setup, detach("main"), &[], both_ok(), both_ok());

    let helper = GitperoxideSwitch {
        helper: Path::new(HELPER),
    };
    for format in Format::ALL {
        let repo = detached(format);
        let head = repo.git_dir().join("HEAD");
        let identity = |path: &Path| {
            let metadata = std::fs::symlink_metadata(path).expect("HEAD exists");
            (
                snapshot::inode_and_ctime(&metadata),
                metadata.modified().ok(),
            )
        };
        let before = identity(&head);
        let op = Op::Detach(repo.rev("main"));
        let result = helper.switch(&repo.path, &op, Mode::Safe, &[]);
        assert_eq!(result, ok(), "{format:?}");
        assert_eq!(identity(&head), before, "{format:?}: HEAD was written");
    }
}

#[test]
fn annotated_tags_are_detached_at() {
    let setup = |format| {
        let repo = basic(format);
        repo.git(&["tag", "-a", "-m", "tag", "va", "feature"]);
        repo
    };
    check_both_modes(setup, detach("va"), &[], both_ok);
}

// Unborn branches.

/// A repository whose `HEAD` refers to `main`, which does not exist, with the branch `feature`.
/// With `index`, the index has the staged file `s`; otherwise there is no index file.
fn unborn(format: Format, index: bool) -> Repo {
    let repo = basic(format);
    repo.git(&["symbolic-ref", "HEAD", "refs/heads/unborn"]);
    std::fs::remove_file(repo.index_path()).expect("remove the index");
    for file in ["a", "b"] {
        std::fs::remove_file(repo.path.join(file)).expect("remove a file");
    }
    if index {
        repo.write("s", "s\n");
        repo.git(&["add", "s"]);
    }
    repo
}

#[test]
fn unborn_head_to_a_branch_and_to_a_detached_head() {
    for index in [false, true] {
        check_both_modes(
            |format| unborn(format, index),
            switch("feature"),
            &[],
            both_ok,
        );
        check_both_modes(
            |format| unborn(format, index),
            detach("feature"),
            &[],
            both_ok,
        );
    }
}

/// git removes the reflog of the unborn branch it leaves with `switch`, and keeps it with
/// `--detach`. gitperoxide refuses to remove it.
#[test]
fn reflogs_of_unborn_branches() {
    let setup = |format| {
        let repo = unborn(format, false);
        let log = repo.common_dir().join("logs/refs/heads/unborn");
        std::fs::write(log, "").expect("write the reflog");
        repo
    };
    check_both_modes(setup, switch("feature"), &[], || {
        Differ(ok(), unsupported())
    });
    check_both_modes(setup, detach("feature"), &[], both_ok);
}

// The shapes of `HEAD`.

#[test]
fn head_through_a_symbolic_branch() {
    let setup = |format| {
        let repo = basic(format);
        repo.git(&["symbolic-ref", "refs/heads/sym", "refs/heads/feature"]);
        repo.git(&["symbolic-ref", "HEAD", "refs/heads/sym"]);
        repo.git(&["reset", "--quiet", "--hard"]);
        repo
    };
    check_both_modes(setup, switch("main"), &[], both_ok);
    // git compares the branch with where `HEAD` leads, and writes `HEAD` all the same.
    check_both_modes(setup, switch("feature"), &[], both_ok);
}

#[test]
fn head_at_a_ref_outside_the_branches() {
    let setup = |format| {
        let repo = basic(format);
        repo.git(&["update-ref", "refs/remotes/origin/x", "main"]);
        repo.git(&["symbolic-ref", "HEAD", "refs/remotes/origin/x"]);
        repo
    };
    check_both_modes(setup, switch("feature"), &[], both_ok);
    // Leading nowhere: `(invalid)`.
    let setup = |format| {
        let repo = basic(format);
        repo.git(&["symbolic-ref", "HEAD", "refs/foo/bar"]);
        std::fs::remove_file(repo.index_path()).expect("remove the index");
        for file in ["a", "b"] {
            std::fs::remove_file(repo.path.join(file)).expect("remove a file");
        }
        repo
    };
    check_both_modes(setup, switch("main"), &[], both_ok);
}

#[test]
fn symbolic_branches() {
    let setup = |format| {
        let repo = basic(format);
        repo.git(&["symbolic-ref", "refs/heads/sym", "refs/heads/feature"]);
        repo.git(&["symbolic-ref", "refs/heads/dangling", "refs/heads/none"]);
        repo
    };
    check_both_modes(setup, switch("sym"), &[], both_ok);
    check_both_modes(setup, switch("dangling"), &[], || {
        Both(CheckoutResult::NotABranch)
    });
}

/// git reads at most five refs to resolve one: four symbolic refs before the branch pass, five
/// do not.
#[test]
fn chains_of_symbolic_branches() {
    let chain = |length: usize| {
        move |format| {
            let repo = basic(format);
            let mut next = "refs/heads/feature".to_owned();
            for link in (1..=length).rev() {
                let name = format!("refs/heads/s{link}");
                repo.git(&["symbolic-ref", &name, &next]);
                next = name;
            }
            repo
        }
    };
    check_both_modes(chain(4), switch("s1"), &[], both_ok);
    check_both_modes(chain(5), switch("s1"), &[], || {
        Both(CheckoutResult::NotABranch)
    });
}

// Names.

#[test]
fn branches_in_packed_refs_only() {
    let setup = |format| {
        let repo = basic(format);
        repo.git(&["pack-refs", "--all"]);
        repo
    };
    check_both_modes(setup, switch("feature"), &[], both_ok);
}

#[test]
fn branches_with_the_name_of_a_tag() {
    let setup = |format| {
        let repo = basic(format);
        repo.git(&["branch", "x", "feature"]);
        repo.git(&["tag", "x", "main"]);
        repo
    };
    check_both_modes(setup, switch("x"), &[], both_ok);
}

#[test]
fn targets_that_are_not_branches_or_commits_are_refused() {
    let setup = |format| {
        let repo = basic(format);
        // git refuses to make such a branch.
        let tree = repo.rev("feature^{tree}");
        repo.write_git_file("refs/heads/tree", &format!("{tree}\n"));
        repo.git(&["tag", "v1", "feature"]);
        repo
    };
    check_both_modes(setup, switch("tree"), &[], || {
        Both(CheckoutResult::NotACommit)
    });
    check_both_modes(setup, switch("none"), &[], || {
        Both(CheckoutResult::NotABranch)
    });
    check_both_modes(
        setup,
        |_| Op::Switch("refs/tags/v1".into()),
        &[],
        || Both(CheckoutResult::NotABranch),
    );
    check_both_modes(setup, detach("feature^{tree}"), &[], || {
        Both(CheckoutResult::NotACommit)
    });
}

// Reflogs.

#[test]
fn reflog_settings() {
    for value in [None, Some("true"), Some("false"), Some("always")] {
        for with_log in [false, true] {
            let setup = |format| {
                let repo = basic(format);
                if let Some(value) = value {
                    repo.git(&["config", "core.logAllRefUpdates", value]);
                }
                if !with_log {
                    std::fs::remove_file(repo.git_dir().join("logs/HEAD"))
                        .expect("remove the reflog");
                }
                repo
            };
            check_both_modes(setup, switch("feature"), &[], both_ok);
            check_both_modes(setup, detach("feature"), &[], both_ok);
        }
    }
}

/// git writes nothing where `logs/HEAD` is an empty directory, and fails where it is a directory
/// with something in it or `logs` is a file, after checking out the tree.
#[test]
fn reflogs_in_unexpected_places_are_not_supported() {
    let empty_dir = |format| {
        let repo = basic(format);
        let log = repo.git_dir().join("logs/HEAD");
        std::fs::remove_file(&log).expect("remove the reflog");
        std::fs::create_dir(&log).expect("create a directory");
        repo
    };
    check_both_modes(empty_dir, switch("feature"), &[], || {
        Differ(ok(), unsupported())
    });
    let full_dir = |format| {
        let repo = empty_dir(format);
        std::fs::write(repo.git_dir().join("logs/HEAD/x"), "").expect("write a file");
        repo
    };
    check_both_modes(full_dir, switch("feature"), &[], || {
        Differ(CheckoutResult::HeadNotUpdated, unsupported())
    });
    let logs_file = |format| {
        let repo = basic(format);
        let logs = repo.git_dir().join("logs");
        std::fs::remove_dir_all(&logs).expect("remove the reflogs");
        std::fs::write(&logs, "").expect("write a file");
        repo
    };
    check_both_modes(logs_file, switch("feature"), &[], || {
        Differ(CheckoutResult::HeadNotUpdated, unsupported())
    });
}

const NO_COMMITTER: Env<'static> = &[("GIT_COMMITTER_NAME", None), ("GIT_COMMITTER_EMAIL", None)];

#[test]
fn committers_from_the_configuration() {
    // `user.*`, which `git::init` sets.
    check_both_modes(basic, switch("feature"), NO_COMMITTER, both_ok);
    let committer = |format| {
        let repo = basic(format);
        repo.git(&["config", "committer.name", "Committer"]);
        repo.git(&["config", "committer.email", "committer@example.com"]);
        repo
    };
    check_both_modes(committer, switch("feature"), NO_COMMITTER, both_ok);
    // An empty `committer.name` falls back to `user.name`.
    let empty = |format| {
        let repo = basic(format);
        repo.git(&["config", "committer.name", ""]);
        repo
    };
    check_both_modes(empty, switch("feature"), NO_COMMITTER, both_ok);
    // `EMAIL` without any key for an e-mail.
    let email = |format| {
        let repo = basic(format);
        repo.git(&["config", "--unset", "user.email"]);
        repo
    };
    let with_email: Env<'_> = &[
        ("GIT_COMMITTER_NAME", None),
        ("GIT_COMMITTER_EMAIL", None),
        ("EMAIL", Some("env@example.com")),
    ];
    check_both_modes(email, switch("feature"), with_email, both_ok);
}

/// Without a configured identity, the committer is made up. git takes the name from the user's
/// full name and may look up the host's domain, so the names are not compared, only the rest.
#[test]
fn committers_are_made_up_where_none_is_configured() {
    let nobody = |format| {
        let repo = basic(format);
        repo.git(&["config", "--unset", "user.name"]);
        repo.git(&["config", "--unset", "user.email"]);
        repo
    };
    let helper = GitperoxideSwitch {
        helper: Path::new(HELPER),
    };
    // The line of the reflog without the committer, and the committer's name and e-mail address.
    let switched = |driver: &dyn SwitchDriver, format| {
        let repo = nobody(format);
        let op = switch("feature")(&repo);
        let result = driver.switch(&repo.path, &op, Mode::Safe, NO_COMMITTER);
        assert_eq!(result, ok(), "{format:?} {}", driver.name());
        let log = std::fs::read_to_string(repo.git_dir().join("logs/HEAD")).expect("a reflog");
        let line = log.lines().last().expect("a line").to_owned();
        let (before, rest) = line.split_once(" <").expect("an e-mail address");
        let (email, after) = rest.split_once("> ").expect("the end of the address");
        let (ids, name) = before.split_at(2 * (repo.rev("HEAD").len() + 1));
        (format!("{ids}{after}"), name.to_owned(), email.to_owned())
    };
    for format in Format::ALL {
        let (git_line, ..) = switched(&GitSwitch, format);
        let (line, name, email) = switched(&helper, format);
        assert_eq!(line, git_line, "{format:?}");
        assert!(!name.is_empty(), "{format:?}");
        let host = email.strip_prefix(&format!("{name}@"));
        assert!(
            host.is_some_and(|host| !host.is_empty()),
            "{format:?}: {email}"
        );
    }
    let without_reflog = |format| {
        let repo = nobody(format);
        repo.git(&["config", "core.logAllRefUpdates", "false"]);
        std::fs::remove_file(repo.git_dir().join("logs/HEAD")).expect("remove the reflog");
        repo
    };
    check_both_modes(without_reflog, switch("feature"), NO_COMMITTER, both_ok);
}

/// git writes a configured identity that is empty, or removes characters from it, where
/// gitperoxide refuses.
#[test]
fn committers_that_are_empty_or_that_git_changes_are_not_supported() {
    let empty_email = |format| {
        let repo = basic(format);
        repo.git(&["config", "user.email", ""]);
        repo
    };
    let with_email: Env<'_> = &[
        ("GIT_COMMITTER_NAME", None),
        ("GIT_COMMITTER_EMAIL", None),
        ("EMAIL", Some("env@example.com")),
    ];
    check_both_modes(empty_email, switch("feature"), with_email, || {
        Differ(ok(), unsupported())
    });
    for name in [" Test User", "Test User;", "Test <User>"] {
        let env: Env<'_> = &[("GIT_COMMITTER_NAME", Some(name))];
        check_both_modes(basic, switch("feature"), env, || {
            Differ(ok(), unsupported())
        });
    }
}

/// git fails as it reads a key without a value, or a value it cannot read of a key it reads,
/// before it changes anything, also where it writes no reflog line or `HEAD` keeps its value.
/// The exception is `core.logAllRefUpdates` in a switch: git reads it only when it updates `HEAD`,
/// so it fails after it changed the index and the worktree. gitperoxide refuses it before
/// anything changes, as it does with the other keys.
///
/// The git CLI that reads the state fails on such a key too, so the key is in the configuration
/// only while the implementation runs.
#[test]
fn configuration_that_git_fails_on_is_not_supported() {
    let helper = GitperoxideSwitch {
        helper: Path::new(HELPER),
    };
    let without_reflog = |format| {
        let repo = basic(format);
        repo.git(&["config", "core.logAllRefUpdates", "false"]);
        std::fs::remove_file(repo.git_dir().join("logs/HEAD")).expect("remove the reflog");
        repo
    };
    // A detach to the value `HEAD` has, which removes this file where it succeeds.
    let detached_with_state = |format| {
        let repo = detached(format);
        repo.write_git_file("MERGE_MSG", "state\n");
        repo
    };
    let bogus_log = "[core]\n\tlogAllRefUpdates = bogus\n";
    let bogus_only = "[user]\n\tuseConfigOnly = maybe\n";
    // Whether git, too, fails before it changes anything.
    let cases: [(&Setup, &MakeOp, &str, bool); 7] = [
        (&basic, &switch("feature"), "[author]\n\tname\n", true),
        (
            &without_reflog,
            &switch("feature"),
            "[author]\n\tname\n",
            true,
        ),
        (&detached, &detach("main"), "[user]\n\temail\n", true),
        (&basic, &switch("feature"), bogus_log, false),
        (&detached_with_state, &detach("main"), bogus_log, true),
        (&basic, &switch("feature"), bogus_only, true),
        (&detached_with_state, &detach("main"), bogus_only, true),
    ];
    for (setup, op, key, git_changes_nothing) in cases {
        for format in Format::ALL {
            for mode in [Mode::Safe, Mode::Force] {
                for driver in [&GitSwitch as &dyn SwitchDriver, &helper] {
                    let context = format!("{format:?} {mode:?} {}", driver.name());
                    let repo = setup(format);
                    let op = op(&repo);
                    let index_path = repo.index_path();
                    let config_path = repo.common_dir().join("config");
                    let config = std::fs::read(&config_path).expect("read the configuration");
                    let index_before = std::fs::read(&index_path).ok();
                    let before = State::take(&repo);
                    repo.append_config(key);
                    let result = driver.switch(&repo.path, &op, mode, &[]);
                    std::fs::write(&config_path, config).expect("restore the configuration");
                    match driver.name() {
                        "git" => assert!(
                            matches!(result, CheckoutResult::Error(_)),
                            "{context}: {result:?}"
                        ),
                        _ => assert_eq!(without_message(&result), unsupported(), "{context}"),
                    }
                    if driver.name() == "git" && !git_changes_nothing {
                        continue;
                    }
                    let index_after = std::fs::read(&index_path).ok();
                    assert_eq!(index_after, index_before, "{context}: the index changed");
                    assert_eq!(
                        State::take(&repo),
                        before,
                        "{context}: the repository changed"
                    );
                }
            }
        }
    }
}

#[test]
fn committer_dates() {
    let env: Env<'_> = &[("GIT_COMMITTER_DATE", Some("@1700000000 +0900"))];
    check_both_modes(basic, switch("feature"), env, both_ok);
    // git reads other forms as dates, and may write another offset or fail.
    for date in [
        "1700000000 +0000",
        "@1700000000 +0960",
        "@9223372036854775808 +0000",
        "2023-11-14T22:13:20Z",
    ] {
        let env: Env<'_> = &[("GIT_COMMITTER_DATE", Some(date))];
        check_both_modes(basic, switch("feature"), env, || {
            Differ(ok(), unsupported())
        });
    }
}

/// The last line of the reflog of `HEAD` after `op` with `driver`, in a repository made by
/// `setup`, which must succeed.
#[cfg(unix)]
fn last_reflog_line(
    driver: &dyn SwitchDriver,
    setup: &Setup,
    op: &MakeOp,
    format: Format,
    env: Env<'_>,
) -> Vec<u8> {
    let repo = setup(format);
    let op = op(&repo);
    let result = driver.switch(&repo.path, &op, Mode::Safe, env);
    assert_eq!(result, ok(), "{}", driver.name());
    let log = std::fs::read(repo.git_dir().join("logs/HEAD")).expect("read the reflog");
    let line = log
        .strip_suffix(b"\n")
        .expect("a line")
        .rsplit(|byte| *byte == b'\n')
        .next()
        .expect("a line");
    line.to_vec()
}

/// Without `GIT_COMMITTER_DATE`, both write the current time with the offset of the local time
/// zone. The seconds differ between the runs and are left out; the offset is compared.
/// Unix only: the `TZ` values are IANA and POSIX names, which Windows does not read.
#[cfg(unix)]
#[test]
fn reflog_lines_have_the_local_time() {
    let helper = GitperoxideSwitch {
        helper: Path::new(HELPER),
    };
    let without_seconds = |line: Vec<u8>| {
        let tab = line
            .iter()
            .position(|byte| *byte == b'\t')
            .expect("a message");
        let (signature, message) = line.split_at(tab);
        let mut fields: Vec<&[u8]> = signature.rsplitn(3, |byte| *byte == b' ').collect();
        assert!(
            fields[1].iter().all(u8::is_ascii_digit),
            "seconds in {line:?}"
        );
        fields[1] = b"<seconds>";
        fields.reverse();
        let mut normalized = fields.join(&b' ');
        normalized.extend_from_slice(message);
        normalized
    };
    let feature: &MakeOp = &switch("feature");
    for zone in ["UTC", "Asia/Kolkata", "America/St_Johns", "<+0545>-5:45"] {
        let env: Env<'_> = &[("GIT_COMMITTER_DATE", None), ("TZ", Some(zone))];
        for format in Format::ALL {
            let git = last_reflog_line(&GitSwitch, &basic, feature, format, env);
            let ours = last_reflog_line(&helper, &basic, feature, format, env);
            assert_eq!(
                without_seconds(ours).as_bstr(),
                without_seconds(git).as_bstr(),
                "{zone} {format:?}"
            );
        }
    }
}

/// git writes the names of branches as their bytes, also where they are not UTF-8. The branch
/// is only in `packed-refs`, where any filesystem keeps the name.
/// Unix only: on Windows a ref name that is not UTF-8 has no path.
#[cfg(unix)]
#[test]
fn names_that_are_not_utf8_are_written_as_they_are() {
    let helper = GitperoxideSwitch {
        helper: Path::new(HELPER),
    };
    let setup = |format| {
        let repo = basic(format);
        let mut packed = repo.rev("main").into_bytes();
        packed.extend_from_slice(b" refs/heads/caf\xe9\n");
        std::fs::write(repo.git_dir().join("packed-refs"), packed).expect("write packed-refs");
        std::fs::write(repo.git_dir().join("HEAD"), b"ref: refs/heads/caf\xe9\n")
            .expect("write HEAD");
        repo
    };
    let feature: &MakeOp = &switch("feature");
    for format in Format::ALL {
        let git = last_reflog_line(&GitSwitch, &setup, feature, format, &[]);
        let ours = last_reflog_line(&helper, &setup, feature, format, &[]);
        assert!(
            git.ends_with(b"\tcheckout: moving from caf\xe9 to feature"),
            "{:?}",
            git.as_bstr()
        );
        assert_eq!(ours.as_bstr(), git.as_bstr(), "{format:?}");
    }
}

// Operations in progress.

#[test]
fn operations_in_progress_are_refused() {
    for (file, word) in [
        ("MERGE_HEAD", "merging"),
        ("CHERRY_PICK_HEAD", "cherry-picking"),
        ("REVERT_HEAD", "reverting"),
        ("rebase-merge/head-name", "rebasing"),
        ("rebase-apply/head-name", "rebasing"),
        ("rebase-apply/applying", "am"),
    ] {
        let setup = |format| {
            let repo = basic(format);
            let feature = repo.rev("feature");
            repo.write_git_file(file, &format!("{feature}\n"));
            repo
        };
        check_both_modes(setup, switch("feature"), &[], || Both(in_progress(word)));
        check_both_modes(setup, detach("feature"), &[], || Both(in_progress(word)));
    }
    // git reads the first command of the sequence, gitperoxide does not.
    let sequencer = |format| {
        let repo = basic(format);
        let feature = repo.rev("feature");
        repo.write_git_file("sequencer/todo", &format!("pick {feature} c2\n"));
        repo
    };
    check_both_modes(sequencer, switch("feature"), &[], || {
        Differ(in_progress("cherry-picking"), in_progress("sequencer"))
    });
    check_both_modes(sequencer, detach("feature"), &[], || {
        Differ(in_progress("cherry-picking"), in_progress("sequencer"))
    });
}

#[test]
fn bisecting_is_no_operation_in_progress() {
    let setup = |format| {
        let repo = basic(format);
        repo.write_git_file("BISECT_LOG", "# bisect log\n");
        repo
    };
    check_both_modes(setup, switch("feature"), &[], both_ok);
}

#[test]
fn the_state_of_a_branch_is_removed() {
    let setup = |format| {
        let repo = basic(format);
        for file in [
            "MERGE_LABELS",
            "MERGE_MSG",
            "MERGE_MODE",
            "MERGE_RR",
            "SQUASH_MSG",
        ] {
            repo.write_git_file(file, "state\n");
        }
        repo
    };
    check_both_modes(setup, switch("feature"), &[], both_ok);
    check_both_modes(setup, detach("feature"), &[], both_ok);
}

/// git removes `AUTO_MERGE` as a ref, and makes a stash entry of `MERGE_AUTOSTASH`.
#[test]
fn state_that_git_handles_as_refs_is_not_supported() {
    let auto_merge = |format| {
        let repo = basic(format);
        let tree = repo.rev("feature^{tree}");
        repo.write_git_file("AUTO_MERGE", &format!("{tree}\n"));
        repo
    };
    check_both_modes(auto_merge, switch("feature"), &[], || {
        Differ(ok(), unsupported())
    });
    let autostash = |format| {
        let repo = basic(format);
        repo.write("b", "stashed\n");
        let stash = repo.git(&["stash", "create"]);
        repo.git(&["checkout", "--", "b"]);
        repo.write_git_file("MERGE_AUTOSTASH", &format!("{stash}\n"));
        repo
    };
    check_both_modes(autostash, switch("feature"), &[], || {
        Differ(ok(), unsupported())
    });
}

// Worktrees.

/// [`basic`] with a linked worktree `wt` next to the repository, at `feature` or detached there.
fn with_worktree(format: Format, detached: bool) -> Repo {
    let repo = basic(format);
    let mut args = vec!["worktree", "add", "--quiet"];
    if detached {
        args.push("--detach");
    }
    args.extend(["../wt", "feature"]);
    repo.git(&args);
    repo
}

/// The git directory of the linked worktree `wt`.
fn worktree_git_dir(repo: &Repo) -> PathBuf {
    PathBuf::from(repo.git_in("wt", &["rev-parse", "--absolute-git-dir"]))
}

#[test]
fn branches_used_by_other_worktrees_are_refused() {
    check_both_modes(
        |format| with_worktree(format, false),
        switch("feature"),
        &[],
        || Both(in_use("wt")),
    );
    for (file, content) in [
        ("rebase-merge/head-name", "refs/heads/feature\n"),
        ("rebase-apply/head-name", "refs/heads/feature\n"),
    ] {
        let setup = |format| {
            let repo = with_worktree(format, true);
            let file = worktree_git_dir(&repo).join(file);
            std::fs::create_dir_all(file.parent().expect("a parent")).expect("create");
            std::fs::write(file, content).expect("write");
            repo
        };
        check_both_modes(setup, switch("feature"), &[], || Both(in_use("wt")));
    }
    // git looks at `BISECT_START` only where there is `BISECT_LOG`; gitperoxide always does.
    for with_log in [true, false] {
        let setup = |format| {
            let repo = with_worktree(format, true);
            let dir = worktree_git_dir(&repo);
            std::fs::write(dir.join("BISECT_START"), "feature\n").expect("write");
            if with_log {
                std::fs::write(dir.join("BISECT_LOG"), "").expect("write");
            }
            repo
        };
        let expect = || {
            if with_log {
                Both(in_use("wt"))
            } else {
                Differ(ok(), in_use("wt"))
            }
        };
        check_both_modes(setup, switch("feature"), &[], expect);
    }
    let gone = |format| {
        let repo = with_worktree(format, false);
        std::fs::remove_dir_all(repo.root.join("wt")).expect("remove the worktree");
        repo
    };
    check_both_modes(gone, switch("feature"), &[], || Both(in_use("wt")));
    // `--detach` does not look at other worktrees.
    check_both_modes(
        |format| with_worktree(format, false),
        detach("feature"),
        &[],
        both_ok,
    );
}

/// gitperoxide refuses more than git: it checks the branch that `HEAD` already leads to, which
/// git skips, and a branch named only with hexadecimal digits where another worktree rebases a
/// detached `HEAD`, whose id git compares abbreviated.
#[test]
fn branches_that_git_does_not_check_are_refused() {
    let shared = |format| {
        let repo = basic(format);
        repo.git(&["worktree", "add", "--quiet", "--force", "../wt", "main"]);
        repo
    };
    check_both_modes(shared, switch("main"), &[], || Differ(ok(), in_use("wt")));
    let hex = |format| {
        let repo = with_worktree(format, true);
        repo.git(&["branch", "abcd", "feature"]);
        let file = worktree_git_dir(&repo).join("rebase-merge/head-name");
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("create");
        std::fs::write(file, format!("{}\n", repo.rev("feature"))).expect("write");
        repo
    };
    check_both_modes(hex, switch("abcd"), &[], || Differ(ok(), in_use("wt")));
}

/// Worktree administration files made by hand, which git reads as a worktree that uses the
/// branch.
#[test]
fn hand_made_worktree_files() {
    // `BISECT_START` with an id followed by other characters: git reads the id, abbreviated.
    let bisect_garbage = |format| {
        let repo = with_worktree(format, true);
        let short = repo.git(&["rev-parse", "--short=7", "feature"]);
        repo.git(&["branch", &short, "feature"]);
        let dir = worktree_git_dir(&repo);
        let content = format!("{}xyz\n", repo.rev("feature"));
        std::fs::write(dir.join("BISECT_START"), content).expect("write");
        std::fs::write(dir.join("BISECT_LOG"), "").expect("write");
        repo
    };
    let short_name = |repo: &Repo| {
        let short = repo.git(&["rev-parse", "--short=7", "feature"]);
        Op::Switch(format!("refs/heads/{short}"))
    };
    check_both_modes(bisect_garbage, short_name, &[], || Both(in_use("wt")));
    // `HEAD` of the other worktree refers to a ref of that worktree, which leads to the branch.
    let per_worktree = |format| {
        let repo = with_worktree(format, false);
        repo.git_in(
            "wt",
            &["symbolic-ref", "refs/worktree/x", "refs/heads/feature"],
        );
        repo.git_in("wt", &["symbolic-ref", "HEAD", "refs/worktree/x"]);
        repo
    };
    check_both_modes(per_worktree, switch("feature"), &[], || {
        Differ(in_use("wt"), unsupported())
    });
}

/// Symbolic links among the worktree administration files.
#[cfg(unix)]
#[test]
fn symbolic_links_in_worktree_files() {
    // The administration directory of the other worktree is a link to a directory.
    let linked_admin = |format| {
        let repo = with_worktree(format, false);
        let admin = worktree_git_dir(&repo);
        let moved = repo.root.join("wtadmin");
        std::fs::rename(&admin, &moved).expect("move the administration directory");
        std::os::unix::fs::symlink(&moved, &admin).expect("link it");
        repo
    };
    check_both_modes(linked_admin, switch("feature"), &[], || Both(in_use("wt")));
    // `HEAD` of the other worktree is a link to the branch, which git reads as a symbolic ref.
    let linked_head = |format| {
        let repo = with_worktree(format, false);
        let head = worktree_git_dir(&repo).join("HEAD");
        std::fs::remove_file(&head).expect("remove HEAD");
        std::os::unix::fs::symlink("refs/heads/feature", &head).expect("link HEAD");
        repo
    };
    check_both_modes(linked_head, switch("feature"), &[], || {
        Differ(in_use("wt"), unsupported())
    });
    // The same in the main worktree, from a linked one.
    let linked_main_head = |format| {
        let repo = with_worktree(format, false);
        repo.git(&["switch", "--quiet", "--detach"]);
        repo.git(&["branch", "other", "main"]);
        repo.git(&["switch", "--quiet", "other"]);
        let head = repo.git_dir().join("HEAD");
        std::fs::remove_file(&head).expect("remove HEAD");
        std::os::unix::fs::symlink("refs/heads/main", &head).expect("link HEAD");
        Repo {
            path: repo.root.join("wt"),
            ..repo
        }
    };
    check_both_modes(linked_main_head, switch("main"), &[], || {
        Differ(in_use("repo"), unsupported())
    });
}

#[test]
fn symbolic_branches_used_by_other_worktrees() {
    let setup = |format| {
        let repo = with_worktree(format, false);
        repo.git(&["symbolic-ref", "refs/heads/sym", "refs/heads/feature"]);
        repo.git_in("wt", &["symbolic-ref", "HEAD", "refs/heads/sym"]);
        repo
    };
    check_both_modes(setup, switch("feature"), &[], || Both(in_use("wt")));
    // git compares the name as given, gitperoxide also where it leads.
    check_both_modes(setup, switch("sym"), &[], || Differ(ok(), in_use("wt")));
    let rebasing_sym = |format| {
        let repo = with_worktree(format, true);
        repo.git(&["symbolic-ref", "refs/heads/sym", "refs/heads/feature"]);
        let file = worktree_git_dir(&repo).join("rebase-merge/head-name");
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("create");
        std::fs::write(file, "refs/heads/sym\n").expect("write");
        repo
    };
    check_both_modes(rebasing_sym, switch("sym"), &[], || Both(in_use("wt")));
    check_both_modes(rebasing_sym, switch("feature"), &[], both_ok);
}

/// A bare repository with a linked worktree `wt` at `feature`, which switches.
fn bare_with_worktree(format: Format) -> Repo {
    let source = basic(format);
    let root = source.root.clone();
    git::run(&root, &["clone", "--quiet", "--bare", "repo", "bare.git"]);
    git::run(
        &root.join("bare.git"),
        &["worktree", "add", "--quiet", "../wt", "feature"],
    );
    Repo {
        path: root.join("wt"),
        ..source
    }
}

#[test]
fn switching_in_linked_worktrees() {
    let in_worktree = |format| {
        let repo = with_worktree(format, false);
        Repo {
            path: repo.root.join("wt"),
            ..repo
        }
    };
    check_both_modes(in_worktree, switch("main"), &[], || Both(in_use("repo")));
    let other = |format| {
        let repo = in_worktree(format);
        repo.git(&["branch", "other", "main"]);
        repo
    };
    check_both_modes(other, switch("other"), &[], both_ok);
    check_both_modes(in_worktree, detach("main"), &[], both_ok);
    // The branch of a bare main repository is not in use.
    check_both_modes(bare_with_worktree, switch("main"), &[], both_ok);
}

// Failures on the way.

#[test]
fn locks_are_respected() {
    let index_locked = |format| {
        let repo = basic(format);
        let mut lock = repo.index_path().into_os_string();
        lock.push(".lock");
        std::fs::write(lock, "").expect("write the lock");
        repo
    };
    check_both_modes(index_locked, switch("feature"), &[], || {
        Both(CheckoutResult::Locked)
    });
    // git checks out the tree before it fails on `HEAD.lock`; gitperoxide fails first, and
    // changes nothing.
    let head_locked = |format| {
        let repo = basic(format);
        std::fs::write(repo.git_dir().join("HEAD.lock"), "").expect("write the lock");
        repo
    };
    check_both_modes(head_locked, switch("feature"), &[], || {
        Differ(CheckoutResult::HeadNotUpdated, CheckoutResult::HeadError)
    });
}

/// A reflog that cannot be appended to, found only once the tree is checked out: both leave
/// `HEAD` as it was, with the index and the worktree switched.
#[cfg(unix)]
#[test]
fn reflogs_that_cannot_be_written_leave_head() {
    use std::os::unix::fs::PermissionsExt;

    let setup = |format| {
        let repo = basic(format);
        repo.write_git_file("MERGE_MSG", "state\n");
        let log = repo.git_dir().join("logs/HEAD");
        std::fs::set_permissions(log, std::fs::Permissions::from_mode(0o444))
            .expect("make the reflog read-only");
        repo
    };
    check_both_modes(setup, switch("feature"), &[], || {
        Both(CheckoutResult::HeadNotUpdated)
    });
}

/// A file of the target that cannot be written: git updates `HEAD` all the same, gitperoxide
/// leaves `HEAD` and the index as they were.
#[cfg(unix)]
#[test]
fn files_that_cannot_be_written_leave_head() {
    use std::os::unix::fs::PermissionsExt;

    let setup = |format| {
        let repo = basic(format);
        repo.git(&["switch", "--quiet", "feature"]);
        repo.write("d/x", "x\n");
        repo.write("d/new", "new\n");
        repo.git(&["add", "d"]);
        repo.git(&["commit", "--quiet", "-m", "c3"]);
        repo.git(&["switch", "--quiet", "--detach", "HEAD~1"]);
        repo.write("d/x", "x\n");
        repo.git(&["add", "d"]);
        repo.git(&["commit", "--quiet", "-m", "c4"]);
        repo.git(&["switch", "--quiet", "-c", "base"]);
        std::fs::set_permissions(repo.path.join("d"), std::fs::Permissions::from_mode(0o555))
            .expect("make the directory read-only");
        repo
    };
    let helper = GitperoxideSwitch {
        helper: Path::new(HELPER),
    };
    for format in Format::ALL {
        for mode in [Mode::Safe, Mode::Force] {
            let op = |_: &Repo| Op::Switch("refs/heads/feature".into());
            let git = run(&GitSwitch, &setup, &op, format, mode, &[]);
            let ours = run(&helper, &setup, &op, format, mode, &[]);
            let expected = CheckoutResult::WriteFailed {
                failed: vec!["d/new".to_owned()],
                not_removed: Vec::new(),
            };
            assert_eq!(git.result, expected, "{format:?} {mode:?}: git");
            assert_eq!(ours.result, expected, "{format:?} {mode:?}: gitperoxide");
            assert_ne!(
                git.after.git_dir.head, git.before.git_dir.head,
                "{format:?} {mode:?}: git updates HEAD"
            );
            assert_eq!(
                ours.after.git_dir, ours.before.git_dir,
                "{format:?} {mode:?}: gitperoxide changed HEAD or a reflog"
            );
            assert_eq!(
                ours.index_after, ours.index_before,
                "{format:?} {mode:?}: gitperoxide changed the index"
            );
        }
    }
}

/// A file that cannot be removed remains, and `HEAD` is updated, as with git.
#[cfg(unix)]
#[test]
fn files_that_cannot_be_removed_are_reported() {
    use std::os::unix::fs::PermissionsExt;

    let setup = |format| {
        let repo = basic(format);
        repo.write("d/x", "x\n");
        repo.write("d/y", "y\n");
        repo.git(&["add", "d"]);
        repo.git(&["commit", "--quiet", "-m", "c3"]);
        repo.git(&["switch", "--quiet", "-c", "less"]);
        repo.git(&["rm", "--quiet", "d/y"]);
        repo.git(&["commit", "--quiet", "-m", "c4"]);
        repo.git(&["switch", "--quiet", "main"]);
        std::fs::set_permissions(repo.path.join("d"), std::fs::Permissions::from_mode(0o555))
            .expect("make the directory read-only");
        repo
    };
    check_both_modes(setup, switch("less"), &[], || {
        Both(CheckoutResult::Ok {
            not_removed: vec!["d/y".to_owned()],
        })
    });
}

// Untracked and ignored files in the way: `git switch --force` removes them, as Force does.

#[test]
fn untracked_files_in_the_way() {
    let untracked = |format| {
        let repo = basic(format);
        repo.write("f", "untracked\n");
        repo
    };
    check(
        untracked,
        switch("feature"),
        &[],
        Both(refused(Refusal::UntrackedWouldBeOverwritten, "f")),
        both_ok(),
    );
    // git overwrites ignored files with Safe too; gitperoxide refuses.
    let ignored = |format| {
        let repo = untracked(format);
        repo.write_git_file("info/exclude", "f\n");
        repo
    };
    check(
        ignored,
        switch("feature"),
        &[],
        Differ(ok(), refused(Refusal::UntrackedWouldBeOverwritten, "f")),
        both_ok(),
    );
    let directory = |format| {
        let repo = basic(format);
        repo.write("d/x", "x\n");
        repo.git(&["add", "d"]);
        repo.git(&["commit", "--quiet", "-m", "c3"]);
        repo.git(&["switch", "--quiet", "-c", "file"]);
        repo.git(&["rm", "--quiet", "-r", "d"]);
        repo.write("d", "file\n");
        repo.git(&["add", "d"]);
        repo.git(&["commit", "--quiet", "-m", "c4"]);
        repo.git(&["switch", "--quiet", "main"]);
        repo.write("d/untracked", "u\n");
        repo.write("d/ignored", "i\n");
        repo.write_git_file("info/exclude", "ignored\n");
        repo
    };
    check(
        directory,
        switch("file"),
        &[],
        Both(refused(Refusal::WouldLoseUntrackedFiles, "d")),
        both_ok(),
    );
}

// The index and the worktree follow the rules of `checkout::tree`: some of its scenarios run as
// a switch to the target commit, on the branch `target`. git's switch refreshes the index first,
// so it lets a file that was only touched pass, as gitperoxide does.

fn scenario(id: &'static str) -> impl Fn(Format) -> Repo {
    move |format| {
        let built = local_changes::scenario(id).build(format);
        git::run(
            &built.path,
            &["update-ref", "refs/heads/target", &built.target_commit],
        );
        let path = built.path.clone();
        let root = path
            .parent()
            .expect("a parent")
            .canonicalize()
            .expect("canonical");
        Repo {
            _dir: None,
            path: root.join("repo"),
            root,
            _scenario: Some(built),
        }
    }
}

/// Run the scenario `id` as a switch to the branch `target`, and as a detach at its commit.
fn check_scenario(id: &'static str, safe: Expect, force: Expect) {
    check(
        scenario(id),
        switch("target"),
        &[],
        safe.clone(),
        force.clone(),
    );
    check(scenario(id), detach("target"), &[], safe, force);
}

#[test]
fn local_changes_are_kept_refused_or_discarded() {
    check_scenario("1a", both_ok(), both_ok());
    check_scenario("4a", both_ok(), both_ok());
    check_scenario("1d", Both(refused(Refusal::NotUpToDate, "f")), both_ok());
    check_scenario("3k", Both(refused(Refusal::NotUpToDate, "f")), both_ok());
    check_scenario(
        "7a",
        Both(refused(Refusal::UntrackedWouldBeOverwritten, "n")),
        both_ok(),
    );
}

/// `git read-tree -m` refuses a file that was only touched; `git switch` refreshes the index
/// first and lets it pass, as gitperoxide does.
#[test]
fn touched_files_pass() {
    check_scenario("6s1", both_ok(), both_ok());
    check_scenario("6s3", both_ok(), both_ok());
}

/// `main` and `target` have the file `f` with other content, or `target` has none if `removed`.
/// `f` is `content` in `main`, converted as `attributes` say, and is then changed to `edit` with
/// other metadata. The index is not refreshed: git 2.98 would record the metadata of the changed
/// file, and nothing would be left to compare.
fn edited(
    attributes: &'static str,
    [content, edit]: [&'static str; 2],
    removed: bool,
) -> impl Fn(Format) -> Repo {
    move |format| {
        let repo = basic(format);
        repo.git(&["config", "core.autocrlf", "false"]);
        // Added without conversion, so that the blob is `content` whatever the attributes.
        repo.write("f", content);
        repo.git(&["add", "f"]);
        repo.write(".gitattributes", attributes);
        repo.git(&["add", ".gitattributes"]);
        repo.git(&["commit", "--quiet", "-m", "main"]);
        repo.git(&["branch", "target"]);
        repo.git(&["switch", "--quiet", "target"]);
        if removed {
            repo.git(&["rm", "--quiet", "--force", "f"]);
        } else {
            repo.write("f", "other\n");
            repo.git(&["add", "f"]);
        }
        repo.git(&["commit", "--quiet", "-m", "target"]);
        repo.git(&["switch", "--quiet", "--force", "main"]);
        std::fs::remove_file(repo.path.join("f")).expect("remove the file");
        repo.git(&["checkout", "--quiet", "--", "f"]);
        repo.write("f", edit);
        set_modified(&repo, "f", LONG_AGO);
        repo
    }
}

/// A time long before any test.
const LONG_AGO: Duration = Duration::from_secs(1_600_000_000);

fn set_modified(repo: &Repo, path: &str, since_epoch: Duration) {
    std::fs::File::options()
        .write(true)
        .open(repo.path.join(path))
        .and_then(|file| file.set_modified(SystemTime::UNIX_EPOCH + since_epoch))
        .expect("set the modification time");
}

/// Files whose bytes are not those that git writes for their blobs, but that convert to them.
const CONVERTING_TO_THE_BLOB: [(&str, &str, [&str; 2]); 6] = [
    ("CRLF to LF", "f text eol=crlf\n", ["a\nb\n", "a\nb\n"]),
    ("LF to CRLF", "f text eol=lf\n", ["a\nb\n", "a\r\nb\r\n"]),
    ("LF to mixed", "f text eol=lf\n", ["a\nb\n", "a\r\nb\n"]),
    ("CRLF to mixed", "f text eol=crlf\n", ["a\nb\n", "a\nb\r\n"]),
    (
        "LF to CRLF, detected",
        "f text=auto eol=lf\n",
        ["a\nb\n", "a\r\nb\r\n"],
    ),
    ("another id", "f ident\n", ["$Id$\n", "$Id: another $\n"]),
];

/// Such files are not changed for `git status`, and a switch writes over them or removes them.
#[test]
fn files_that_convert_to_their_blobs_are_unchanged() {
    for (name, attributes, contents) in CONVERTING_TO_THE_BLOB {
        for removed in [false, true] {
            println!("{name}, removed: {removed}");
            let setup = edited(attributes, contents, removed);
            check(&setup, switch("target"), &[], both_ok(), both_ok());
        }
    }
}

/// A file is compared with the attributes of the index where the worktree has no `.gitattributes`,
/// whatever the mode of the entry is.
#[test]
fn files_are_compared_with_the_attributes_of_an_executable_file_of_the_index() {
    for dir in ["", "dir/"] {
        let (attributes, file) = (format!("{dir}.gitattributes"), format!("{dir}f"));
        let setup = |format| {
            let repo = basic(format);
            repo.git(&["config", "core.autocrlf", "false"]);
            if !dir.is_empty() {
                std::fs::create_dir(repo.path.join(dir)).expect("create a directory");
            }
            repo.write(&file, "a\nb\n");
            repo.write(&attributes, "f text eol=lf\n");
            repo.git(&["add", "."]);
            repo.git(&["update-index", "--chmod=+x", &attributes]);
            repo.git(&["commit", "--quiet", "-m", "main"]);
            repo.git(&["switch", "--quiet", "--create", "target"]);
            repo.write(&file, "other\n");
            repo.git(&["add", &file]);
            repo.git(&["commit", "--quiet", "-m", "target"]);
            repo.git(&["switch", "--quiet", "--force", "main"]);
            // With Force, which writes the attributes, kept files get another size in the index if
            // they are as new as the index.
            for kept in ["a", "b"] {
                set_modified(&repo, kept, LONG_AGO);
            }
            repo.git(&["update-index", "--refresh"]);
            std::fs::remove_file(repo.path.join(&attributes)).expect("remove the file");
            repo.write(&file, "a\r\nb\r\n");
            set_modified(&repo, &file, LONG_AGO);
            repo
        };
        check(setup, switch("target"), &[], both_ok(), both_ok());
    }
}

/// `f`, whose blob has LF, was written with the CRLF that the `.gitattributes` of the index asks
/// for, whose mode is `mode`. That file is not in the worktree, and `f` was touched since. `target`
/// changes another file.
#[cfg(unix)]
fn touched_without_gitattributes(mode: &str) -> Repo {
    let repo = basic(Format::Sha1);
    repo.git(&["config", "core.autocrlf", "false"]);
    repo.write("f", "a\nb\n");
    repo.write("other", "main\n");
    repo.write(".gitattributes", "f text eol=crlf\n");
    repo.git(&["add", "."]);
    repo.git(&["update-index", mode, ".gitattributes"]);
    repo.git(&["commit", "--quiet", "-m", "main"]);
    repo.git(&["switch", "--quiet", "--create", "target"]);
    repo.write("other", "target\n");
    repo.git(&["commit", "--quiet", "-m", "target", "other"]);
    repo.git(&["switch", "--quiet", "--force", "main"]);
    std::fs::remove_file(repo.path.join("f")).expect("remove the file");
    repo.git(&["checkout", "--quiet", "--", "f"]);
    std::fs::remove_file(repo.path.join(".gitattributes")).expect("remove the file");
    set_modified(&repo, "f", LONG_AGO);
    repo
}

#[cfg(unix)]
fn switch_to_target(repo: &Repo) -> Result<checkout::Outcome, checkout::Error> {
    let opened = gix::open_opts(&repo.path, gix::open::Options::isolated()).expect("open");
    let name = "refs/heads/target".try_into().expect("a ref name");
    checkout::switch(&opened, name, checkout::Mode::Safe)
        .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
}

/// An unchanged file that was touched gets its new metadata in the index, as with git.
#[cfg(unix)]
#[test]
fn touched_files_are_found_unchanged_with_an_executable_gitattributes_of_the_index() {
    for mode in ["--chmod=-x", "--chmod=+x"] {
        let git = touched_without_gitattributes(mode);
        git.git(&["switch", "--quiet", "target"]);
        let ours = touched_without_gitattributes(mode);
        switch_to_target(&ours).expect("switched");
        for repo in [&git, &ours] {
            let stale = snapshot::stat_mismatches(&repo.path);
            assert_eq!(stale.len(), 1, "{mode}: {stale:?}");
            assert!(stale[0].starts_with(".gitattributes"), "{mode}: {stale:?}");
        }
    }
}

/// git takes a directory at the path of a `.gitattributes` for an empty file, and does not look in
/// the index.
#[cfg(unix)]
#[test]
fn a_directory_in_place_of_gitattributes_has_no_attributes() {
    for mode in ["--chmod=-x", "--chmod=+x"] {
        let setup = || {
            let edit = ["a\nb\n", "a\r\nb\r\n"];
            let repo = edited("f text eol=lf\n", edit, false)(Format::Sha1);
            repo.git(&["update-index", mode, ".gitattributes"]);
            std::fs::remove_file(repo.path.join(".gitattributes")).expect("remove the file");
            std::fs::create_dir(repo.path.join(".gitattributes")).expect("create a directory");
            repo
        };
        let git = setup();
        let out = git::output(&git.path, &["switch", "--quiet", "target"]);
        assert_eq!(out.status.code(), Some(1), "{mode}: git refuses");
        let ours = setup();
        let before = Snapshot::take(&ours.path);
        let result = switch_to_target(&ours);
        assert!(
            matches!(&result, Err(checkout::Error::LocalChanges(changes)) if changes.len() == 1),
            "{mode}: {result:?}"
        );
        assert_eq!(Snapshot::take(&ours.path), before, "{mode}");
    }
}

/// git compares files marked assume-unchanged by their metadata alone, with Force too.
#[test]
fn assumed_unchanged_files_that_convert_to_their_blobs_are_refused() {
    for (name, attributes, contents) in CONVERTING_TO_THE_BLOB {
        println!("{name}");
        let setup = |format| {
            let repo = edited(attributes, contents, false)(format);
            repo.git(&["update-index", "--assume-unchanged", "f"]);
            repo
        };
        let refused = || refused(Refusal::NotUpToDate, "f");
        // git reports it in another way with Force.
        let force = Differ(CheckoutResult::Error(String::new()), refused());
        check(setup, switch("target"), &[], Both(refused()), force);
    }
}

#[test]
fn files_that_do_not_convert_to_their_blobs_are_local_changes() {
    for (name, attributes, contents) in [
        ("other text", "f text eol=lf\n", ["a\nb\n", "a\r\nc\r\n"]),
        ("no conversion", "f -text\n", ["a\nb\n", "a\r\nb\r\n"]),
        // A blob with CRLF is not converted.
        (
            "detected, CRLF",
            "f text=auto\n",
            ["a\r\nb\n", "a\r\nb\r\n"],
        ),
    ] {
        println!("{name}");
        let setup = edited(attributes, contents, false);
        let refused = Both(refused(Refusal::NotUpToDate, "f"));
        check(&setup, switch("target"), &[], refused, both_ok());
    }
}

#[cfg(unix)]
#[test]
fn files_that_cannot_be_read_are_local_changes() {
    use std::os::unix::fs::PermissionsExt;

    let edit = ["a\nb\n", "a\r\nb\r\n"];
    let setup = |format| {
        let repo = edited("f text eol=lf\n", edit, false)(format);
        let path = repo.path.join("f");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        repo
    };
    for format in Format::ALL {
        let git = setup(format);
        if std::fs::read(git.path.join("f")).is_ok() {
            // This user may read every file.
            return;
        }
        let out = git::output(&git.path, &["switch", "--quiet", "target"]);
        assert_eq!(out.status.code(), Some(1), "git refuses");

        let repo = setup(format);
        let opened = gix::open_opts(&repo.path, gix::open::Options::isolated()).expect("open");
        let name = "refs/heads/target".try_into().expect("a ref name");
        let result = checkout::switch(&opened, name, checkout::Mode::Safe)
            .execute(&mut gix::progress::Discard, &AtomicBool::new(false));
        assert!(
            matches!(result, Err(checkout::Error::LocalChanges(_))),
            "{result:?}"
        );
    }
}

/// An edit within the second that the index records, of the same size, shows only with
/// `core.useNanosec`.
#[test]
fn modification_times_are_compared_as_configured() {
    for (nanoseconds, safe) in [
        ("false", both_ok()),
        ("true", Both(refused(Refusal::NotUpToDate, "f"))),
    ] {
        let setup = |format| {
            let repo = edited("f -text\n", ["one\n", "one\n"], false)(format);
            // Any edit changes this time.
            repo.git(&["config", "core.trustCTime", "false"]);
            repo.git(&["config", "core.useNanosec", nanoseconds]);
            repo.git(&["update-index", "--refresh"]);
            repo.write("f", "two\n");
            set_modified(&repo, "f", LONG_AGO + Duration::from_millis(500));
            repo
        };
        check(setup, switch("target"), &[], safe, both_ok());
    }
}

#[test]
fn files_and_directories() {
    check_scenario("df_dir_to_file", both_ok(), both_ok());
    check_scenario(
        "df_dir_to_file_untracked",
        Both(refused(Refusal::WouldLoseUntrackedFiles, "d")),
        both_ok(),
    );
    check_scenario(
        "df_dir_to_file_ignored",
        Differ(ok(), refused(Refusal::WouldLoseUntrackedFiles, "d")),
        both_ok(),
    );
}

#[cfg(unix)]
#[test]
fn executable_files_and_symbolic_links() {
    check_scenario("executable_bit_removed", both_ok(), both_ok());
    check_scenario(
        "link_target_changes_in_worktree",
        Both(refused(Refusal::NotUpToDate, "l")),
        both_ok(),
    );
    check_scenario(
        "untracked_link_at_new_file",
        Both(refused(Refusal::UntrackedWouldBeOverwritten, "n")),
        both_ok(),
    );
}

#[test]
fn submodules_and_conversions() {
    check_scenario("add_absent", both_ok(), both_ok());
    check_scenario("chg_clone_old", both_ok(), both_ok());
    check_scenario("co6_add_attributes", both_ok(), both_ok());
    check_scenario("co6_autocrlf_true", both_ok(), both_ok());
}

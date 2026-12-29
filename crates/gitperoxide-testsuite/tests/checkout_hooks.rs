//! Hooks and `checkout::tree`, `checkout::switch` and `checkout::detach`: gitperoxide refuses
//! where git runs a hook, unless the caller skips them.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use gitperoxide::checkout::{self, Error, Mode, Operation};
use gitperoxide::gix;
use gitperoxide_testsuite::driver;
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::snapshot::{self, Snapshot};

/// The hooks that a checkout could be thought to run, and the ones it runs.
const EVENTS: [&str; 9] = [
    "pre-commit",
    "post-commit",
    "pre-merge-commit",
    "post-merge",
    "post-rewrite",
    "pre-push",
    "post-index-change",
    "reference-transaction",
    "post-checkout",
];

#[derive(Debug, Clone, Copy)]
enum Op {
    Tree,
    Switch,
    Detach,
}

impl Op {
    const ALL: [Op; 3] = [Op::Tree, Op::Switch, Op::Detach];

    /// The hooks that git runs, for which gitperoxide refuses.
    fn events(self) -> &'static [&'static str] {
        match self {
            Op::Tree => &["post-index-change"],
            Op::Switch | Op::Detach => &[
                "post-index-change",
                "reference-transaction",
                "post-checkout",
            ],
        }
    }

    fn git_args(self, branch: &str, mode: Mode) -> Vec<&str> {
        let force = mode == Mode::Force;
        match self {
            Op::Tree if force => vec!["read-tree", "--reset", "-u", branch],
            Op::Tree => vec!["read-tree", "-m", "-u", "HEAD", branch],
            Op::Switch if force => vec!["switch", "--quiet", "--force", branch],
            Op::Switch => vec!["switch", "--quiet", branch],
            Op::Detach if force => vec!["switch", "--quiet", "--force", "--detach", branch],
            Op::Detach => vec!["switch", "--quiet", "--detach", branch],
        }
    }
}

struct Repo {
    dir: tempfile::TempDir,
    path: PathBuf,
}

impl Repo {
    /// A repository at `main` with the file `a`, which the branch `feature` changes.
    fn new() -> Repo {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let path = dir.path().join("repo");
        git::init(&path, Format::Sha1, false);
        git::commit(&path, "a", "1\n", "c1");
        git::run(&path, &["branch", "-M", "main"]);
        git::run(&path, &["switch", "--quiet", "-c", "feature"]);
        git::commit(&path, "a", "2\n", "c2");
        git::run(&path, &["switch", "--quiet", "main"]);
        Repo { dir, path }
    }

    /// The file to which hooks of the configuration write their event.
    fn ran(&self) -> PathBuf {
        self.dir.path().join("ran")
    }

    /// Configure a hook for `event` that writes the event to [`Repo::ran()`].
    fn configure_hook(&self, event: &str) {
        let ran = git::shell_path(&self.ran());
        let command = format!("echo {event} >>'{ran}'");
        git::run(
            &self.path,
            &["config", &format!("hook.x-{event}.event"), event],
        );
        git::run(
            &self.path,
            &["config", &format!("hook.x-{event}.command"), &command],
        );
    }

    fn checkout(&self, op: Op, branch: &str, mode: Mode, skip: bool) -> Result<(), Error> {
        let repo = driver::open(&self.path);
        let id = gix::ObjectId::from_hex(git::run(&self.path, &["rev-parse", branch]).as_bytes())
            .expect("a valid object id");
        let name = gix::refs::FullName::try_from(format!("refs/heads/{branch}")).expect("valid");
        let prepare = match op {
            Op::Tree => checkout::tree(&repo, id, mode),
            Op::Switch => checkout::switch(&repo, name.as_ref(), mode),
            Op::Detach => checkout::detach(&repo, id, mode),
        };
        // Refusing is the default.
        let prepare = if skip {
            prepare.skip_hooks(true)
        } else {
            prepare
        };
        prepare
            .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
            .map(drop)
    }

    /// Expect a refusal without any change, and return its message.
    fn refused(&self, op: Op, branch: &str, mode: Mode) -> String {
        let state = || {
            (
                std::fs::read(self.path.join(".git/index")).expect("read the index"),
                Snapshot::take(&self.path),
                snapshot::git_dir(&self.path),
            )
        };
        let before = state();
        let result = self.checkout(op, branch, mode, false);
        assert!(state() == before, "{op:?} {mode:?}: something changed");
        match result {
            Err(Error::Unsupported(message)) => message,
            other => panic!("{op:?} {mode:?}: {other:?}"),
        }
    }
}

/// The hooks that gitperoxide looks for are those that git runs, also where the target is what is
/// checked out already.
#[test]
fn git_runs_the_hooks_that_are_refused() {
    for op in Op::ALL {
        for mode in [Mode::Safe, Mode::Force] {
            let repo = Repo::new();
            for event in EVENTS {
                repo.configure_hook(event);
            }
            // The second time, everything is as the target has it.
            for _ in 0..2 {
                let _ = std::fs::remove_file(repo.ran());
                git::run(&repo.path, &op.git_args("feature", mode));
                let ran = std::fs::read_to_string(repo.ran()).expect("hooks ran");
                let ran: BTreeSet<&str> = ran
                    .lines()
                    .filter_map(|line| line.split_whitespace().next())
                    .collect();
                let expected: BTreeSet<&str> = op.events().iter().copied().collect();
                assert_eq!(ran, expected, "{op:?} {mode:?}");
            }
        }
    }
}

#[test]
fn hooks_are_refused_unless_skipped() {
    for op in Op::ALL {
        for mode in [Mode::Safe, Mode::Force] {
            for event in op.events() {
                let repo = Repo::new();
                repo.configure_hook(event);
                let message = repo.refused(op, "feature", mode);
                assert!(message.contains(event), "{op:?} {event}: {message}");

                repo.checkout(op, "feature", mode, true)
                    .unwrap_or_else(|err| panic!("{op:?} {event}: {err:?}"));
                assert_eq!(read(&repo.path.join("a")), "2\n", "{op:?} {event}");
                assert!(!repo.ran().exists(), "{op:?} {event}: the hook ran");
            }
        }
    }
}

#[test]
fn hooks_that_git_does_not_run_are_no_reason_to_refuse() {
    for op in Op::ALL {
        let repo = Repo::new();
        for event in EVENTS {
            if !op.events().contains(&event) {
                repo.configure_hook(event);
            }
        }
        repo.checkout(op, "feature", Mode::Safe, false)
            .unwrap_or_else(|err| panic!("{op:?}: {err:?}"));
        assert_eq!(read(&repo.path.join("a")), "2\n", "{op:?}");
        assert!(!repo.ran().exists(), "{op:?}: a hook ran");
    }
}

/// `HEAD` is not written then, but git runs its hooks.
#[test]
fn hooks_are_refused_where_head_stays() {
    let repo = Repo::new();
    git::run(&repo.path, &["switch", "--quiet", "--detach", "main"]);
    repo.configure_hook("reference-transaction");
    let message = repo.refused(Op::Detach, "main", Mode::Safe);
    assert!(message.contains("reference-transaction"), "{message}");
}

#[test]
fn hook_files_are_refused() {
    let repo = Repo::new();
    let hooks = repo.path.join(".git/hooks");
    std::fs::create_dir_all(&hooks).expect("create the directory");
    let hook = hooks.join("post-checkout");
    std::fs::write(&hook, "#!/bin/sh\nexit 0\n").expect("write the hook");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // git ignores a file that is not executable.
        let set = |mode| {
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(mode))
                .expect("set permissions");
        };
        set(0o644);
        repo.checkout(Op::Switch, "feature", Mode::Safe, false)
            .expect("switched");
        git::run(&repo.path, &["switch", "--quiet", "main"]);
        set(0o755);
    }
    let message = repo.refused(Op::Switch, "feature", Mode::Safe);
    assert!(message.contains("post-checkout"), "{message}");
}

/// What skipping hooks does not get past is told first.
#[test]
fn other_reasons_to_refuse_come_first() {
    for op in Op::ALL {
        let repo = Repo::new();
        repo.configure_hook("post-index-change");
        git::run(&repo.path, &["config", "core.sparseCheckout", "true"]);
        let message = repo.refused(op, "feature", Mode::Safe);
        assert!(message.contains("sparse"), "{op:?}: {message}");
    }
    for op in [Op::Switch, Op::Detach] {
        let repo = Repo::new();
        repo.configure_hook("post-index-change");
        let feature = git::run(&repo.path, &["rev-parse", "feature"]);
        std::fs::write(repo.path.join(".git/MERGE_HEAD"), format!("{feature}\n"))
            .expect("write MERGE_HEAD");
        let result = repo.checkout(op, "feature", Mode::Safe, false);
        assert!(
            matches!(result, Err(Error::OperationInProgress(Operation::Merge))),
            "{op:?}: {result:?}"
        );
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).expect("read file")
}

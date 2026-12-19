//! Pull scenarios: one server repository, and for each implementation a client that pulls from it.
//!
//! git pulls with `git pull --ff-only` for [`Mode::Safe`]. For [`Mode::Force`] it fetches with
//! `git fetch` and then resets with `git reset --hard` to the commit that gitperoxide moves to:
//! that of the single ref to merge in `FETCH_HEAD` where it leads `HEAD` forward or `HEAD` is
//! unborn, and `HEAD`'s own where `HEAD` has it already. Where there is no single ref to merge or
//! the histories diverged, git only fetches.

use std::path::Path;
use std::sync::atomic::AtomicBool;

use gitperoxide::gix;
use gitperoxide::pull;

use crate::driver::{Mode, open};
use crate::git::{self, ReflogLine};
use crate::snapshot::Snapshot;
use crate::tls;

/// What a pull changes in a repository with a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    /// The index, the worktree, `HEAD` and the refs.
    pub snapshot: Snapshot,
    /// The lines of all reflogs, without identities and times.
    pub reflogs: Vec<ReflogLine>,
    /// The content of `ORIG_HEAD`, if it exists.
    pub orig_head: Option<String>,
    /// The content of `FETCH_HEAD`, if it exists.
    pub fetch_head: Option<String>,
    /// The names of the files in the git directory, without the directories.
    pub files: Vec<String>,
}

impl State {
    /// The state of the repository whose worktree is `dir`.
    pub fn take(dir: &Path) -> State {
        let git_dir = dir.join(".git");
        let mut files: Vec<String> = std::fs::read_dir(&git_dir)
            .expect("readable git directory")
            .map(|entry| entry.expect("readable entry"))
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        State {
            snapshot: Snapshot::take(dir),
            reflogs: git::reflogs(&git_dir),
            orig_head: std::fs::read_to_string(git_dir.join("ORIG_HEAD")).ok(),
            fetch_head: std::fs::read_to_string(git_dir.join("FETCH_HEAD")).ok(),
            files,
        }
    }
}

/// Pull into the worktree `repo` with git, and return whether it succeeded and what it printed.
pub fn git_pull(repo: &Path, mode: Mode) -> (bool, String) {
    let run = |args: &[&str]| {
        let out = git::output(repo, args);
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    match mode {
        Mode::Safe => run(&["pull", "--ff-only"]),
        Mode::Force => {
            let (fetched, stderr) = run(&["fetch"]);
            if !fetched {
                return (false, stderr);
            }
            match reset_target(repo) {
                Some(target) => run(&["reset", "--hard", "--quiet", &target]),
                None => (false, format!("{stderr}nothing to reset to")),
            }
        }
    }
}

/// The commit that a pull with [`Mode::Force`] resets to, if there is one.
fn reset_target(repo: &Path) -> Option<String> {
    let fetch_head = std::fs::read_to_string(repo.join(".git/FETCH_HEAD")).ok()?;
    let heads: Vec<&str> = fetch_head
        .lines()
        .filter(|line| !line.contains("\tnot-for-merge\t"))
        .filter_map(|line| line.split('\t').next())
        .collect();
    let [head] = heads.as_slice() else {
        return None;
    };
    let fetched = git::rev_parse(repo, &format!("{head}^{{commit}}"))?;
    let Some(current) = git::rev_parse(repo, "HEAD") else {
        return Some(fetched);
    };
    let is_ancestor = |a: &str, b: &str| {
        git::output(repo, &["merge-base", "--is-ancestor", a, b])
            .status
            .success()
    };
    if is_ancestor(&fetched, &current) {
        Some(current)
    } else if is_ancestor(&current, &fetched) {
        Some(fetched)
    } else {
        None
    }
}

/// Pull into the worktree `repo` with gitperoxide, after `configure` adjusted the pull. Proxies are
/// disabled.
pub fn pull(
    repo: &Path,
    mode: Mode,
    configure: impl FnOnce(pull::Prepare<'_>) -> pull::Prepare<'_>,
) -> Result<pull::Outcome, pull::Error> {
    tls::install_crypto_provider();
    let repo = open(repo);
    let mode = match mode {
        Mode::Safe => pull::Mode::Safe,
        Mode::Force => pull::Mode::Force,
    };
    let prepare = pull::fast_forward(&repo, mode)
        .with_http_client(Box::new(|builder| Ok(builder.no_proxy())));
    configure(prepare).execute(&mut gix::progress::Discard, &AtomicBool::new(false))
}

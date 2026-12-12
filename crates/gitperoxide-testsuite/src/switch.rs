//! `switch` and `detach`, run with `git switch` or with gitperoxide.
//!
//! gitperoxide reads the committer and `GIT_COMMITTER_DATE` from the environment of the process,
//! as git does. A test cannot give each scenario its own environment within the test process,
//! whose environment all threads share, so gitperoxide runs in a helper process
//! (`gitperoxide-switch`, built from `src/bin/gitperoxide-switch.rs`) with the environment that git
//! gets.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

use gitperoxide::checkout;
use gitperoxide::gix;

use crate::driver::{CheckoutResult, Mode, Refusal, open};
use crate::git;

/// The date both implementations write to reflogs, in the only form gitperoxide accepts.
pub const DATE: &str = "@1700000000 +0000";

/// What `HEAD` is moved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// `switch` to the branch of this full name, such as `refs/heads/main`. git is given the name
    /// without `refs/heads/`, or for another name its last component.
    Switch(String),
    /// `detach` at the object of this hexadecimal id, which git is given as it is.
    Detach(String),
}

impl Op {
    /// The arguments of `git switch` after the options.
    fn git_args(&self) -> Vec<String> {
        match self {
            Op::Switch(name) => {
                let short = name
                    .strip_prefix("refs/heads/")
                    .unwrap_or_else(|| name.rsplit('/').next().unwrap_or(name));
                vec![short.to_owned()]
            }
            Op::Detach(id) => vec!["--detach".to_owned(), id.clone()],
        }
    }
}

/// Environment variables for one run: set to the value, or removed with `None`. They apply after
/// the variables that every run gets: [`git::isolate`], `GIT_COMMITTER_DATE` set to [`DATE`], and
/// neither `GIT_REFLOG_ACTION` nor `EMAIL`.
pub type Env<'a> = &'a [(&'a str, Option<&'a str>)];

/// Runs `switch` and `detach`.
pub trait SwitchDriver {
    /// A name for messages.
    fn name(&self) -> &'static str;

    /// Move `HEAD` of the worktree `repo` as `op` says, with the environment `env`.
    fn switch(&self, repo: &Path, op: &Op, mode: Mode, env: Env<'_>) -> CheckoutResult;
}

/// The environment of a run.
fn command(program: &Path, dir: &Path, env: Env<'_>) -> Command {
    let mut cmd = Command::new(program);
    git::isolate(&mut cmd);
    cmd.env("GIT_COMMITTER_DATE", DATE)
        .env_remove("GIT_REFLOG_ACTION")
        .env_remove("EMAIL")
        .current_dir(dir);
    for (name, value) in env {
        match value {
            Some(value) => cmd.env(name, value),
            None => cmd.env_remove(name),
        };
    }
    cmd
}

/// `git switch`, with `--force` for [`Mode::Force`].
pub struct GitSwitch;

impl SwitchDriver for GitSwitch {
    fn name(&self) -> &'static str {
        "git"
    }

    fn switch(&self, repo: &Path, op: &Op, mode: Mode, env: Env<'_>) -> CheckoutResult {
        let mut cmd = command(Path::new("git"), repo, env);
        cmd.arg("switch");
        if mode == Mode::Force {
            cmd.arg("--force");
        }
        cmd.args(op.git_args());
        let out = cmd.output().expect("run git switch");
        parse_git(out.status.success(), &String::from_utf8_lossy(&out.stderr))
    }
}

/// Read what `git switch` did from its exit status and standard error.
fn parse_git(success: bool, stderr: &str) -> CheckoutResult {
    let mut not_removed = Vec::new();
    let mut failed = Vec::new();
    let mut refused: Vec<(Refusal, String)> = Vec::new();
    let mut listing: Option<Refusal> = None;
    let headers = [
        (
            "error: Your local changes to the following files would be overwritten by checkout:",
            Refusal::NotUpToDate,
        ),
        (
            "error: The following untracked working tree files would be overwritten by checkout:",
            Refusal::UntrackedWouldBeOverwritten,
        ),
        (
            "error: The following untracked working tree files would be removed by checkout:",
            Refusal::UntrackedWouldBeRemoved,
        ),
        (
            "error: Updating the following directories would lose untracked files in them:",
            Refusal::WouldLoseUntrackedFiles,
        ),
    ];
    for line in stderr.lines() {
        if let Some(kind) = listing {
            if let Some(path) = line.strip_prefix('\t') {
                refused.push((kind, path.to_owned()));
                continue;
            }
            listing = None;
        }
        if let Some((_, kind)) = headers.iter().find(|(header, _)| line == *header) {
            listing = Some(*kind);
            continue;
        }
        let warning = line
            .strip_prefix("warning: unable to unlink '")
            .or_else(|| line.strip_prefix("warning: unable to rmdir '"));
        if let Some(rest) = warning {
            not_removed.extend(rest.split_once('\'').map(|(path, _)| path.to_owned()));
        } else if let Some(rest) = line.strip_prefix("error: unable to unlink old '") {
            failed.extend(rest.split_once('\'').map(|(path, _)| path.to_owned()));
        } else if let Some(rest) = line.strip_prefix("error: unable to create file ") {
            failed.extend(rest.rsplit_once(": ").map(|(path, _)| path.to_owned()));
        }
    }
    not_removed.sort();
    failed.sort();
    if !failed.is_empty() {
        return CheckoutResult::WriteFailed {
            failed,
            not_removed,
        };
    }
    if success {
        return CheckoutResult::Ok { not_removed };
    }
    if !refused.is_empty() {
        return CheckoutResult::LocalChanges(refused);
    }
    if let Some(rest) = stderr.split("is already used by worktree at '").nth(1) {
        let path = rest.split('\'').next().unwrap_or_default();
        return CheckoutResult::BranchInUse(PathBuf::from(path));
    }
    if let Some(rest) = stderr.split("fatal: cannot switch branch while ").nth(1) {
        let word = rest.lines().next().unwrap_or_default();
        return CheckoutResult::InProgress(word.to_owned());
    }
    let contains = |text: &str| stderr.contains(text);
    if contains("cannot switch branch in the middle of an am session") {
        CheckoutResult::InProgress("am".to_owned())
    } else if contains("you need to resolve your current index first") {
        CheckoutResult::Unmerged
    } else if contains("fatal: a branch is expected") || contains("fatal: invalid reference") {
        CheckoutResult::NotABranch
    } else if contains("Cannot switch branch to a non-commit") || contains("unable to read tree") {
        CheckoutResult::NotACommit
    } else if contains("index.lock': File exists") {
        CheckoutResult::Locked
    } else if contains("fatal: unable to update HEAD") {
        CheckoutResult::HeadNotUpdated
    } else {
        CheckoutResult::Error(stderr.to_owned())
    }
}

/// gitperoxide's [`checkout::switch()`] and [`checkout::detach()`], run by the helper process
/// at `helper`.
pub struct GitperoxideSwitch<'a> {
    /// The helper `gitperoxide-switch`.
    pub helper: &'a Path,
}

impl SwitchDriver for GitperoxideSwitch<'_> {
    fn name(&self) -> &'static str {
        "gitperoxide"
    }

    fn switch(&self, repo: &Path, op: &Op, mode: Mode, env: Env<'_>) -> CheckoutResult {
        let mut cmd = command(self.helper, repo, env);
        let (kind, target) = match op {
            Op::Switch(name) => ("switch", name),
            Op::Detach(id) => ("detach", id),
        };
        let mode = match mode {
            Mode::Safe => "safe",
            Mode::Force => "force",
        };
        cmd.args([kind, target, mode]);
        let out = cmd.output().expect("run the helper");
        assert!(
            out.status.success(),
            "the helper failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        decode(&String::from_utf8(out.stdout).expect("UTF-8 output"))
    }
}

/// Run `switch` or `detach` in the repository at the current directory, as the helper does, and
/// return the result in the form that the driver reads.
pub fn run_and_encode(kind: &str, target: &str, mode: &str) -> String {
    // An absolute path, so that the paths in errors are.
    let repo = open(&std::env::current_dir().expect("a current directory"));
    let mode = match mode {
        "safe" => checkout::Mode::Safe,
        "force" => checkout::Mode::Force,
        other => panic!("unknown mode {other}"),
    };
    let prepare = match kind {
        "switch" => {
            let name: &gix::refs::FullNameRef = target.try_into().expect("a valid ref name");
            checkout::switch(&repo, name, mode)
        }
        "detach" => {
            let id = gix::ObjectId::from_hex(target.as_bytes()).expect("a valid object id");
            checkout::detach(&repo, id, mode)
        }
        other => panic!("unknown operation {other}"),
    };
    let result = prepare.execute(&mut gix::progress::Discard, &AtomicBool::new(false));
    encode(&result)
}

fn paths(errors: &[checkout::PathError]) -> Vec<String> {
    let mut paths: Vec<String> = errors.iter().map(|err| err.path.to_string()).collect();
    paths.sort();
    paths
}

/// One line per item: a keyword, then tab-separated fields.
fn encode(result: &Result<checkout::Outcome, checkout::Error>) -> String {
    let lines = |head: &str, lists: &[(&str, Vec<String>)]| {
        let mut out = format!("{head}\n");
        for (name, items) in lists {
            for item in items {
                out.push_str(&format!("{name}\t{item}\n"));
            }
        }
        out
    };
    let single = |head: &str, value: &str| format!("{head}\t{}\n", value.replace('\n', " "));
    match result {
        Ok(outcome) => lines("ok", &[("not_removed", paths(&outcome.not_removed))]),
        Err(checkout::Error::Write {
            failed,
            not_removed,
            ..
        }) => lines(
            "write_failed",
            &[
                ("failed", paths(failed)),
                ("not_removed", paths(not_removed)),
            ],
        ),
        Err(checkout::Error::LocalChanges(changes)) => {
            let mut out = "local_changes\n".to_owned();
            for change in changes {
                let kind = match change.kind {
                    checkout::LocalChangeKind::NotUpToDate => "not_up_to_date",
                    checkout::LocalChangeKind::WouldOverwrite => "would_overwrite",
                    checkout::LocalChangeKind::UntrackedWouldBeOverwritten => {
                        "untracked_overwritten"
                    }
                    checkout::LocalChangeKind::UntrackedWouldBeRemoved => "untracked_removed",
                    checkout::LocalChangeKind::WouldLoseUntracked => "would_lose_untracked",
                    other => panic!("unknown kind of local change {other:?}"),
                };
                out.push_str(&format!("{kind}\t{}\n", change.path));
            }
            out
        }
        Err(checkout::Error::Unmerged) => "unmerged\n".to_owned(),
        Err(checkout::Error::Unsupported(message)) => single("unsupported", message),
        Err(checkout::Error::NotABranch(_)) => "not_a_branch\n".to_owned(),
        Err(checkout::Error::NotACommit(_)) => "not_a_commit\n".to_owned(),
        Err(checkout::Error::OperationInProgress(operation)) => {
            let word = match operation {
                checkout::Operation::Merge => "merging",
                checkout::Operation::Am => "am",
                checkout::Operation::Rebase => "rebasing",
                checkout::Operation::CherryPick => "cherry-picking",
                checkout::Operation::Revert => "reverting",
                checkout::Operation::Sequencer => "sequencer",
                other => panic!("unknown operation {other:?}"),
            };
            single("in_progress", word)
        }
        Err(checkout::Error::BranchInUse { worktree, .. }) => {
            single("branch_in_use", &worktree.to_string_lossy())
        }
        Err(checkout::Error::Locked) => "locked\n".to_owned(),
        Err(checkout::Error::Head(_)) => "head_error\n".to_owned(),
        Err(checkout::Error::HeadNotUpdated { source, .. }) => {
            single("head_not_updated", &source.to_string())
        }
        Err(err) => {
            let mut message = err.to_string();
            let mut source = std::error::Error::source(err);
            while let Some(err) = source {
                message.push_str(&format!(": {err}"));
                source = err.source();
            }
            single("error", &message)
        }
    }
}

/// Read what [`encode`] wrote.
fn decode(text: &str) -> CheckoutResult {
    let mut lines = text.lines();
    let first = lines.next().expect("a result");
    let (head, value) = first.split_once('\t').unwrap_or((first, ""));
    let fields: Vec<(&str, &str)> = lines
        .map(|line| line.split_once('\t').expect("a field"))
        .collect();
    let list = |name: &str| -> Vec<String> {
        fields
            .iter()
            .filter(|(field, _)| *field == name)
            .map(|(_, value)| (*value).to_owned())
            .collect()
    };
    match head {
        "ok" => CheckoutResult::Ok {
            not_removed: list("not_removed"),
        },
        "write_failed" => CheckoutResult::WriteFailed {
            failed: list("failed"),
            not_removed: list("not_removed"),
        },
        "local_changes" => CheckoutResult::LocalChanges(
            fields
                .iter()
                .map(|(kind, path)| {
                    let refusal = match *kind {
                        "not_up_to_date" => Refusal::NotUpToDate,
                        "would_overwrite" => Refusal::WouldOverwrite,
                        "untracked_overwritten" => Refusal::UntrackedWouldBeOverwritten,
                        "untracked_removed" => Refusal::UntrackedWouldBeRemoved,
                        _ => Refusal::WouldLoseUntrackedFiles,
                    };
                    (refusal, (*path).to_owned())
                })
                .collect(),
        ),
        "unmerged" => CheckoutResult::Unmerged,
        "unsupported" => CheckoutResult::Unsupported(value.to_owned()),
        "not_a_branch" => CheckoutResult::NotABranch,
        "not_a_commit" => CheckoutResult::NotACommit,
        "in_progress" => CheckoutResult::InProgress(value.to_owned()),
        "branch_in_use" => CheckoutResult::BranchInUse(PathBuf::from(value)),
        "locked" => CheckoutResult::Locked,
        "head_not_updated" => CheckoutResult::HeadNotUpdated,
        "head_error" => CheckoutResult::HeadError,
        _ => CheckoutResult::Error(value.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_refusals_of_git_switch_are_read() {
        let stderr = "error: Your local changes to the following files would be overwritten by \
                      checkout:\n\ta\n\tb\nPlease commit your changes or stash them before you \
                      switch branches.\nerror: The following untracked working tree files would \
                      be overwritten by checkout:\n\tf\nAborting\n";
        assert_eq!(
            parse_git(false, stderr),
            CheckoutResult::LocalChanges(vec![
                (Refusal::NotUpToDate, "a".to_owned()),
                (Refusal::NotUpToDate, "b".to_owned()),
                (Refusal::UntrackedWouldBeOverwritten, "f".to_owned()),
            ])
        );
        assert_eq!(
            parse_git(
                false,
                "fatal: cannot switch branch while merging\nConsider ..."
            ),
            CheckoutResult::InProgress("merging".to_owned())
        );
        assert_eq!(
            parse_git(
                false,
                "fatal: 'feature' is already used by worktree at '/tmp/x/wt'\n"
            ),
            CheckoutResult::BranchInUse(PathBuf::from("/tmp/x/wt"))
        );
    }

    #[test]
    fn results_are_encoded_and_decoded() {
        let result = Err(checkout::Error::OperationInProgress(
            checkout::Operation::Rebase,
        ));
        assert_eq!(
            decode(&encode(&result)),
            CheckoutResult::InProgress("rebasing".to_owned())
        );
        let result = Ok(checkout::Outcome::default());
        assert_eq!(
            decode(&encode(&result)),
            CheckoutResult::Ok {
                not_removed: Vec::new()
            }
        );
    }
}

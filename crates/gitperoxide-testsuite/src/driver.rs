//! Implementation-independent operations, run with the git CLI or with gitperoxide.

use std::path::Path;
use std::sync::atomic::AtomicBool;

use gitperoxide::gix;
use gitperoxide::push;

use crate::git;

/// Where to push to.
#[derive(Debug, Clone)]
pub enum Remote {
    /// A remote configured in the repository, by name.
    Named(String),
    /// A URL with no remote configured for it.
    Url(String),
}

/// Why an update was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// The update is not a fast-forward of the remote's value.
    NonFastForward,
    /// The remote's value is not known locally.
    FetchFirst,
    /// The remote ref is an existing tag.
    AlreadyExists,
    /// The remote's value or the new value is not a commit.
    NeedsForce,
    /// Refused for another reason.
    Other(String),
}

/// The result of pushing one update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushResult {
    /// The remote ref now has the pushed value.
    Ok,
    /// The update was refused.
    Rejected(Rejection),
    /// The push failed as a whole.
    Error(String),
}

/// Operations a scenario performs, independent of the implementation.
pub trait Driver {
    /// A name for messages.
    fn name(&self) -> &'static str;

    /// Push `local` (an object id) to `remote_ref` of `remote`, allowing only a fast-forward.
    fn push_fast_forward(
        &self,
        repo: &Path,
        remote: &Remote,
        local: &str,
        remote_ref: &str,
    ) -> PushResult;
}

/// The reference implementation.
pub struct GitCli;

impl Driver for GitCli {
    fn name(&self) -> &'static str {
        "git"
    }

    fn push_fast_forward(
        &self,
        repo: &Path,
        remote: &Remote,
        local: &str,
        remote_ref: &str,
    ) -> PushResult {
        let target = match remote {
            Remote::Named(name) => name,
            Remote::Url(url) => url,
        };
        let refspec = format!("{local}:{remote_ref}");
        let out = git::output(repo, &["push", "--porcelain", target, &refspec]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = stdout.lines().find_map(|line| {
            let mut fields = line.split('\t');
            let flag = fields.next()?;
            let (_, to) = fields.next()?.split_once(':')?;
            let summary = fields.next().unwrap_or_default();
            (to == remote_ref).then(|| (flag.to_owned(), summary.to_owned()))
        });
        match line {
            Some((flag, _)) if flag == " " || flag == "=" || flag == "*" => PushResult::Ok,
            Some((flag, summary)) if flag == "!" => {
                PushResult::Rejected(if summary.contains("(non-fast-forward)") {
                    Rejection::NonFastForward
                } else if summary.contains("(fetch first)") {
                    Rejection::FetchFirst
                } else if summary.contains("(already exists)") {
                    Rejection::AlreadyExists
                } else if summary.contains("(needs force)") {
                    Rejection::NeedsForce
                } else {
                    Rejection::Other(summary)
                })
            }
            _ => PushResult::Error(format!("{stdout}{}", String::from_utf8_lossy(&out.stderr))),
        }
    }
}

/// The implementation under test.
pub struct Gitperoxide;

impl Driver for Gitperoxide {
    fn name(&self) -> &'static str {
        "gitperoxide"
    }

    fn push_fast_forward(
        &self,
        repo: &Path,
        remote: &Remote,
        local: &str,
        remote_ref: &str,
    ) -> PushResult {
        let update = push::Update {
            local: Some(gix::ObjectId::from_hex(local.as_bytes()).expect("valid object id")),
            remote_ref: remote_ref.try_into().expect("valid ref name"),
            expect: push::Expect::FastForward,
        };
        match push_with_gitperoxide(repo, remote, vec![update]) {
            Ok(outcome) => {
                let [update] = outcome.updates.as_slice() else {
                    return PushResult::Error(format!("expected one result: {outcome:?}"));
                };
                match &update.status {
                    push::Status::Ok => PushResult::Ok,
                    push::Status::Rejected(push::Rejection::NonFastForward) => {
                        PushResult::Rejected(Rejection::NonFastForward)
                    }
                    push::Status::Rejected(push::Rejection::FetchFirst) => {
                        PushResult::Rejected(Rejection::FetchFirst)
                    }
                    push::Status::Rejected(push::Rejection::AlreadyExists) => {
                        PushResult::Rejected(Rejection::AlreadyExists)
                    }
                    push::Status::Rejected(push::Rejection::NeedsForce) => {
                        PushResult::Rejected(Rejection::NeedsForce)
                    }
                    push::Status::Rejected(other) => {
                        PushResult::Rejected(Rejection::Other(format!("{other:?}")))
                    }
                }
            }
            Err(err) => PushResult::Error(err.to_string()),
        }
    }
}

/// Open `repo` without reading the environment or global configuration, as the tests require.
pub fn open(repo: &Path) -> gix::Repository {
    gix::open_opts(repo, gix::open::Options::isolated()).expect("open repository")
}

/// Push `updates` with gitperoxide, for scenarios that check gitperoxide's own errors.
///
/// Proxies are disabled, since the test server runs on the loopback interface.
pub fn push_with_gitperoxide(
    repo: &Path,
    remote: &Remote,
    updates: Vec<push::Update>,
) -> Result<push::Outcome, push::Error> {
    let repo = open(repo);
    let remote = match remote {
        Remote::Named(name) => repo.find_remote(name.as_str()).expect("remote exists"),
        Remote::Url(url) => repo.remote_at(url.as_str()).expect("valid URL"),
    };
    let mut prepare =
        push::prepare(remote).with_http_client(Box::new(|builder| Ok(builder.no_proxy())));
    for update in updates {
        prepare = prepare.update(update);
    }
    let interrupt = AtomicBool::new(false);
    prepare.execute(&mut gix::progress::Discard, &interrupt)
}

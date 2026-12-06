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

/// The condition under which an update is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// Create the ref, or fast-forward it.
    FastForward,
    /// Only create the ref.
    Absent,
    /// Update the ref whatever its value is.
    Force,
    /// Update the ref only if it has this value, given as a full hexadecimal object id.
    Exactly(String),
}

/// Why an update was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// The update is not a fast-forward of the remote's value.
    NonFastForward,
    /// The remote's value is not known locally.
    FetchFirst,
    /// The remote's value differs from what was expected.
    Stale,
    /// The remote ref is an existing tag.
    AlreadyExists,
    /// The remote's value or the new value is not a commit.
    NeedsForce,
    /// The remote refused it, with this reason.
    Remote(String),
    /// Refused for another reason.
    Other(String),
}

/// The result of pushing one update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushResult {
    /// The remote ref now has the pushed value.
    Ok,
    /// The remote ref already had the value; nothing was sent for it.
    UpToDate,
    /// The update was refused.
    Rejected(Rejection),
    /// The push failed as a whole.
    Error(String),
}

/// Operations a scenario performs, independent of the implementation.
pub trait Driver {
    /// A name for messages.
    fn name(&self) -> &'static str;

    /// Push `local` (an object id) to `remote_ref` of `remote` under the condition `expect`.
    fn push(
        &self,
        repo: &Path,
        remote: &Remote,
        local: &str,
        remote_ref: &str,
        expect: Expect,
    ) -> PushResult;
}

/// The reference implementation.
pub struct GitCli;

impl Driver for GitCli {
    fn name(&self) -> &'static str {
        "git"
    }

    fn push(
        &self,
        repo: &Path,
        remote: &Remote,
        local: &str,
        remote_ref: &str,
        expect: Expect,
    ) -> PushResult {
        let target = match remote {
            Remote::Named(name) => name,
            Remote::Url(url) => url,
        };
        let refspec = match expect {
            Expect::Force => format!("+{local}:{remote_ref}"),
            _ => format!("{local}:{remote_ref}"),
        };
        let lease = match &expect {
            Expect::Absent => Some(format!("--force-with-lease={remote_ref}:")),
            Expect::Exactly(old) => Some(format!("--force-with-lease={remote_ref}:{old}")),
            Expect::FastForward | Expect::Force => None,
        };
        let mut args = vec!["push", "--porcelain"];
        if let Some(lease) = &lease {
            args.push(lease);
        }
        args.extend([target.as_str(), refspec.as_str()]);
        let out = git::output(repo, &args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = stdout.lines().find_map(|line| {
            let mut fields = line.split('\t');
            let flag = fields.next()?;
            let (_, to) = fields.next()?.split_once(':')?;
            let summary = fields.next().unwrap_or_default();
            (to == remote_ref).then(|| (flag.to_owned(), summary.to_owned()))
        });
        match line {
            Some((flag, _)) if flag == " " || flag == "*" || flag == "+" => PushResult::Ok,
            Some((flag, _)) if flag == "=" => PushResult::UpToDate,
            Some((flag, summary)) if flag == "!" => PushResult::Rejected(
                if let Some(reason) = summary
                    .strip_prefix("[remote rejected] (")
                    .and_then(|rest| rest.strip_suffix(')'))
                {
                    Rejection::Remote(reason.to_owned())
                } else if summary.contains("(stale info)") {
                    Rejection::Stale
                } else if summary.contains("(non-fast-forward)") {
                    Rejection::NonFastForward
                } else if summary.contains("(fetch first)") {
                    Rejection::FetchFirst
                } else if summary.contains("(already exists)") {
                    Rejection::AlreadyExists
                } else if summary.contains("(needs force)") {
                    Rejection::NeedsForce
                } else {
                    Rejection::Other(summary)
                },
            ),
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

    fn push(
        &self,
        repo: &Path,
        remote: &Remote,
        local: &str,
        remote_ref: &str,
        expect: Expect,
    ) -> PushResult {
        let update = push::Update {
            local: Some(gix::ObjectId::from_hex(local.as_bytes()).expect("valid object id")),
            remote_ref: remote_ref.try_into().expect("valid ref name"),
            expect: match expect {
                Expect::FastForward => push::Expect::FastForward,
                Expect::Absent => push::Expect::Absent,
                Expect::Force => push::Expect::Force,
                Expect::Exactly(old) => push::Expect::Exactly(
                    gix::ObjectId::from_hex(old.as_bytes()).expect("valid object id"),
                ),
            },
        };
        match push_with_gitperoxide(repo, remote, vec![update]) {
            Ok(outcome) => {
                let [update] = outcome.updates.as_slice() else {
                    return PushResult::Error(format!("expected one result: {outcome:?}"));
                };
                match &update.status {
                    push::Status::Ok => PushResult::Ok,
                    push::Status::UpToDate => PushResult::UpToDate,
                    push::Status::Rejected(push::Rejection::Stale) => {
                        PushResult::Rejected(Rejection::Stale)
                    }
                    push::Status::Rejected(push::Rejection::Remote(reason)) => {
                        PushResult::Rejected(Rejection::Remote(reason.clone()))
                    }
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
                    other => PushResult::Error(format!("unknown status {other:?}")),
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

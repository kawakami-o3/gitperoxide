//! Implementation-independent operations, run with the git CLI or with gitperoxide.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use gitperoxide::checkout;
use gitperoxide::gix;
use gitperoxide::push;

use crate::git;
use crate::tls;

/// Where to push to.
#[derive(Debug, Clone)]
pub enum Remote {
    /// A remote configured in the repository, by name.
    Named(String),
    /// A URL. Remotes that are configured with it have their remote-tracking refs updated.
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
    /// The remote does not accept deleting refs.
    DeletesNotSupported,
    /// The push is atomic and another update was rejected before sending.
    AtomicPushFailed,
    /// The remote reported no status for it.
    NotReported,
    /// The remote refused it, with this reason.
    Remote(String),
    /// Refused for another reason.
    Other(String),
}

/// The result of pushing one update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushResult {
    /// The remote ref now has the pushed value, or was deleted.
    Ok,
    /// The remote ref already had the value; nothing was sent for it.
    UpToDate,
    /// The update was refused.
    Rejected(Rejection),
    /// The push failed as a whole, with this message. Messages are not compared between
    /// implementations.
    Error(String),
    /// The push failed as a whole because the remote required credentials and none were
    /// accepted, with this message. Messages are not compared between implementations.
    AuthenticationError(String),
}

/// One update of a push.
#[derive(Debug, Clone)]
pub struct UpdateSpec {
    /// The object id to push, or `None` to delete the remote ref.
    pub local: Option<String>,
    /// The full name of the remote ref.
    pub remote_ref: String,
    /// The condition under which it is sent.
    pub expect: Expect,
}

impl UpdateSpec {
    /// Push `local` to `remote_ref` under `expect`.
    pub fn new(local: &str, remote_ref: &str, expect: Expect) -> UpdateSpec {
        UpdateSpec {
            local: Some(local.to_owned()),
            remote_ref: remote_ref.to_owned(),
            expect,
        }
    }

    /// Delete `remote_ref` under `expect`.
    pub fn delete(remote_ref: &str, expect: Expect) -> UpdateSpec {
        UpdateSpec {
            local: None,
            remote_ref: remote_ref.to_owned(),
            expect,
        }
    }
}

/// A push of any number of updates.
#[derive(Debug, Clone)]
pub struct PushRequest {
    /// Where to push to.
    pub remote: Remote,
    /// The updates, in order.
    pub updates: Vec<UpdateSpec>,
    /// Apply all updates or none.
    pub atomic: bool,
    /// Push options to send.
    pub push_options: Vec<String>,
    /// The CA certificate to trust for https, if any. Without it, no certificate is trusted.
    pub ca_file: Option<PathBuf>,
}

impl PushRequest {
    /// A non-atomic push of `updates` to `remote` without push options.
    pub fn new(remote: Remote, updates: Vec<UpdateSpec>) -> PushRequest {
        PushRequest {
            remote,
            updates,
            atomic: false,
            push_options: Vec::new(),
            ca_file: None,
        }
    }
}

/// What a push reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushReport {
    /// For each push URL of the remote, in order, one result per update, in the order of the
    /// request. An update without a result, also at a URL that was not tried, has
    /// [`PushResult::Error`]. A push that failed before connecting has one entry.
    pub destinations: Vec<Vec<PushResult>>,
    /// The lines of the remote's messages (side-band 2), without the `remote: ` prefix and
    /// trailing whitespace.
    pub remote_messages: Vec<String>,
}

impl PushReport {
    /// The results of a push to a single URL.
    pub fn single(&self) -> Vec<PushResult> {
        assert_eq!(self.destinations.len(), 1, "one push URL: {self:?}");
        self.destinations[0].clone()
    }
}

/// How a checkout treats local changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Keep local changes and refuse to overwrite them.
    Safe,
    /// Discard local changes.
    Force,
}

impl Mode {
    /// Both modes, for running a scenario once per mode.
    pub const ALL: [Mode; 2] = [Mode::Safe, Mode::Force];
}

/// Why a checkout refused to lose a local change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The file was changed in the worktree.
    NotUpToDate,
    /// The index entry has staged changes.
    WouldOverwrite,
    /// An untracked file is in the way of a new path.
    UntrackedWouldBeOverwritten,
    /// An untracked file is at a path whose deletion is staged.
    UntrackedWouldBeRemoved,
    /// A directory with untracked files is at a path where the target has a file, or at a
    /// tracked path that the target removes.
    WouldLoseUntrackedFiles,
}

/// The result of a checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutResult {
    /// The index and the worktree were moved to the target, except for the files listed, which
    /// could not be removed and remain untracked.
    Ok {
        /// The paths that could not be removed, sorted.
        not_removed: Vec<String>,
    },
    /// Some files could not be written, so the index was not written.
    WriteFailed {
        /// The paths that could not be written, sorted.
        failed: Vec<String>,
        /// The paths that could not be removed, sorted.
        not_removed: Vec<String>,
    },
    /// The checkout was refused, as it would lose local changes. git reports the first only.
    LocalChanges(Vec<(Refusal, String)>),
    /// The checkout was refused, as the index has unmerged entries.
    Unmerged,
    /// gitperoxide refused the checkout as unsupported, with this message.
    Unsupported(String),
    /// A switch was refused, as the ref is not a branch.
    NotABranch,
    /// A switch or detach was refused, as the target does not lead to a commit.
    NotACommit,
    /// A switch or detach was refused, as an operation is in progress: git's word for it
    /// (`merging`, `am`, `rebasing`, `cherry-picking`, `reverting`), or `sequencer` for
    /// gitperoxide's [`checkout::Operation::Sequencer`].
    InProgress(String),
    /// A switch was refused, as another worktree uses the branch: the root of that worktree.
    BranchInUse(PathBuf),
    /// The checkout was refused, as the index is locked.
    Locked,
    /// A switch or detach checked out the tree, but did not update `HEAD`.
    HeadNotUpdated,
    /// gitperoxide's switch or detach failed on `HEAD` before anything changed
    /// ([`checkout::Error::Head`]).
    HeadError,
    /// The checkout failed for another reason, with this message. Messages are not compared
    /// between implementations.
    Error(String),
}

/// Operations a scenario performs, independent of the implementation.
pub trait Driver {
    /// A name for messages.
    fn name(&self) -> &'static str;

    /// Check out `target` (the hexadecimal id of a tree, or of a commit or tag leading to one)
    /// into the index and the worktree of `repo`, without changing `HEAD`.
    fn checkout_tree(&self, repo: &Path, target: &str, mode: Mode) -> CheckoutResult;

    /// Run `request` in `repo`.
    fn push_all(&self, repo: &Path, request: &PushRequest) -> PushReport;

    /// Push `local` (an object id) to `remote_ref` of `remote` under the condition `expect`.
    fn push(
        &self,
        repo: &Path,
        remote: &Remote,
        local: &str,
        remote_ref: &str,
        expect: Expect,
    ) -> PushResult {
        let request = PushRequest::new(
            remote.clone(),
            vec![UpdateSpec::new(local, remote_ref, expect)],
        );
        self.push_all(repo, &request)
            .single()
            .pop()
            .expect("one result per update")
    }
}

/// The reference implementation.
///
/// Credentials come from the credential helpers configured in the repository; the terminal is
/// never asked (`GIT_TERMINAL_PROMPT=0`).
pub struct GitCli;

impl Driver for GitCli {
    fn name(&self) -> &'static str {
        "git"
    }

    /// `git read-tree -m -u <HEAD^{tree}> <target>` for [`Mode::Safe`], with the empty tree if
    /// `HEAD` is unborn, and `git read-tree --reset -u <target>` for [`Mode::Force`].
    fn checkout_tree(&self, repo: &Path, target: &str, mode: Mode) -> CheckoutResult {
        let out = match mode {
            Mode::Safe => {
                let head =
                    git::rev_parse(repo, "HEAD^{tree}").unwrap_or_else(|| git::empty_tree(repo));
                git::output(repo, &["read-tree", "-m", "-u", &head, target])
            }
            Mode::Force => git::output(repo, &["read-tree", "--reset", "-u", target]),
        };
        let stderr = String::from_utf8_lossy(&out.stderr);
        let mut not_removed = Vec::new();
        let mut failed = Vec::new();
        for line in stderr.lines() {
            // A file, or the directory of a submodule, that git could not remove.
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
        let refusals = [
            (
                "error: Entry '",
                "' not uptodate. Cannot merge.",
                Refusal::NotUpToDate,
            ),
            (
                "error: Entry '",
                "' would be overwritten by merge. Cannot merge.",
                Refusal::WouldOverwrite,
            ),
            (
                "error: Untracked working tree file '",
                "' would be overwritten by merge.",
                Refusal::UntrackedWouldBeOverwritten,
            ),
            (
                "error: Untracked working tree file '",
                "' would be removed by merge.",
                Refusal::UntrackedWouldBeRemoved,
            ),
            (
                "error: Updating '",
                "' would lose untracked files in it",
                Refusal::WouldLoseUntrackedFiles,
            ),
        ];
        let refused: Vec<(Refusal, String)> = stderr
            .lines()
            .filter_map(|line| {
                refusals.iter().find_map(|(prefix, suffix, refusal)| {
                    let path = line.strip_prefix(prefix)?.strip_suffix(suffix)?;
                    Some((*refusal, path.to_owned()))
                })
            })
            .collect();
        if out.status.success() {
            CheckoutResult::Ok { not_removed }
        } else if !failed.is_empty() {
            CheckoutResult::WriteFailed {
                failed,
                not_removed,
            }
        } else if !refused.is_empty() {
            CheckoutResult::LocalChanges(refused)
        } else if stderr.contains("You need to resolve your current index first") {
            CheckoutResult::Unmerged
        } else {
            CheckoutResult::Error(stderr.into_owned())
        }
    }

    fn push_all(&self, repo: &Path, request: &PushRequest) -> PushReport {
        let target = match &request.remote {
            Remote::Named(name) => name,
            Remote::Url(url) => url,
        };
        let mut args: Vec<String> = Vec::new();
        if let Some(ca_file) = &request.ca_file {
            // Git for Windows uses schannel by default, which checks the test CA's revocation
            // status and fails; OpenSSL takes the CA from `http.sslCAInfo` as on other platforms.
            if cfg!(windows) {
                args.extend(["-c".into(), "http.sslBackend=openssl".into()]);
            }
            args.push("-c".into());
            args.push(format!(
                "http.sslCAInfo={}",
                ca_file.to_str().expect("temporary paths are UTF-8")
            ));
        }
        args.extend(["push".into(), "--porcelain".into()]);
        if request.atomic {
            args.push("--atomic".into());
        }
        for option in &request.push_options {
            args.push(format!("--push-option={option}"));
        }
        for update in &request.updates {
            let remote_ref = &update.remote_ref;
            match &update.expect {
                Expect::Absent => args.push(format!("--force-with-lease={remote_ref}:")),
                Expect::Exactly(old) => args.push(format!("--force-with-lease={remote_ref}:{old}")),
                Expect::FastForward | Expect::Force => {}
            }
        }
        args.push(target.clone());
        for update in &request.updates {
            let force = if update.expect == Expect::Force {
                "+"
            } else {
                ""
            };
            let local = update.local.as_deref().unwrap_or_default();
            args.push(format!("{force}{local}:{}", update.remote_ref));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let urls: Vec<String> = match &request.remote {
            Remote::Named(name) => {
                let out = git::output(repo, &["remote", "get-url", "--push", "--all", name]);
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(str::to_owned)
                    .collect()
            }
            Remote::Url(url) => vec![url.clone()],
        };
        let out = git::output(repo, &args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let remote_messages = stderr
            .split(['\n', '\r'])
            .filter_map(|line| line.strip_prefix("remote: "))
            .map(|line| line.trim_end().to_owned())
            .collect();
        let results = |lines: &[&str]| -> Vec<PushResult> {
            let result = |update: &UpdateSpec| {
                let line = lines.iter().find_map(|line| {
                    let mut fields = line.split('\t');
                    let flag = fields.next()?;
                    let (_, to) = fields.next()?.split_once(':')?;
                    let summary = fields.next().unwrap_or_default();
                    (to == update.remote_ref).then(|| (flag.to_owned(), summary.to_owned()))
                });
                match line {
                    Some((flag, _)) if [" ", "*", "+", "-"].contains(&flag.as_str()) => {
                        PushResult::Ok
                    }
                    Some((flag, _)) if flag == "=" => PushResult::UpToDate,
                    Some((flag, summary)) if flag == "!" => {
                        PushResult::Rejected(parse_rejection(summary))
                    }
                    _ if is_authentication_failure(&stderr) => {
                        PushResult::AuthenticationError(format!("{stdout}{stderr}"))
                    }
                    _ => PushResult::Error(format!("{stdout}{stderr}")),
                }
            };
            request.updates.iter().map(result).collect()
        };
        let lines: Vec<&str> = stdout.lines().collect();
        let destinations = if urls.len() > 1 {
            // git names only the URLs for which it reports a ref.
            let mut sections: Vec<(&str, &[&str])> = lines
                .chunk_by(|_, line| !line.starts_with("To "))
                .filter_map(|section| Some((section[0].strip_prefix("To ")?, section)))
                .collect();
            urls.iter()
                .map(|url| match sections.iter().position(|(to, _)| to == url) {
                    Some(index) => results(sections.remove(index).1),
                    None => results(&[]),
                })
                .collect()
        } else {
            vec![results(&lines)]
        };
        PushReport {
            destinations,
            remote_messages,
        }
    }
}

fn is_authentication_failure(stderr: &str) -> bool {
    [
        "Authentication failed for",
        "could not read Username",
        "could not read Password",
    ]
    .iter()
    .any(|text| stderr.contains(text))
}

fn parse_rejection(summary: String) -> Rejection {
    if let Some(reason) = summary
        .strip_prefix("[remote rejected] (")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        return Rejection::Remote(reason.to_owned());
    }
    // Over HTTP, git reports a deletion the remote does not accept (no `delete-refs`) as a remote
    // rejection without a reason; it is the only rejection git reports that way.
    if summary == "[remote rejected]" {
        return Rejection::DeletesNotSupported;
    }
    let known = [
        ("(stale info)", Rejection::Stale),
        ("(non-fast-forward)", Rejection::NonFastForward),
        ("(fetch first)", Rejection::FetchFirst),
        ("(already exists)", Rejection::AlreadyExists),
        ("(needs force)", Rejection::NeedsForce),
        (
            "(remote does not support deleting refs)",
            Rejection::DeletesNotSupported,
        ),
        ("(atomic push failed)", Rejection::AtomicPushFailed),
        ("(remote failed to report status)", Rejection::NotReported),
    ];
    known
        .into_iter()
        .find(|(text, _)| summary.contains(text))
        .map_or(Rejection::Other(summary), |(_, rejection)| rejection)
}

/// The implementation under test.
///
/// Credentials come from the credential helpers configured in the repository
/// ([`push::Prepare::with_credential_helpers()`]), which never prompt.
pub struct Gitperoxide;

impl Driver for Gitperoxide {
    fn name(&self) -> &'static str {
        "gitperoxide"
    }

    fn checkout_tree(&self, repo: &Path, target: &str, mode: Mode) -> CheckoutResult {
        let paths = |errors: &[checkout::PathError]| {
            let mut paths: Vec<String> = errors.iter().map(|err| err.path.to_string()).collect();
            paths.sort();
            paths
        };
        match checkout_with_gitperoxide(repo, target, mode, false) {
            Ok(outcome) => CheckoutResult::Ok {
                not_removed: paths(&outcome.not_removed),
            },
            Err(checkout::Error::Write {
                failed,
                not_removed,
                ..
            }) => CheckoutResult::WriteFailed {
                failed: paths(&failed),
                not_removed: paths(&not_removed),
            },
            Err(checkout::Error::LocalChanges(changes)) => CheckoutResult::LocalChanges(
                changes
                    .iter()
                    .map(|change| {
                        let refusal = match change.kind {
                            checkout::LocalChangeKind::NotUpToDate => Refusal::NotUpToDate,
                            checkout::LocalChangeKind::WouldOverwrite => Refusal::WouldOverwrite,
                            checkout::LocalChangeKind::UntrackedWouldBeOverwritten => {
                                Refusal::UntrackedWouldBeOverwritten
                            }
                            checkout::LocalChangeKind::UntrackedWouldBeRemoved => {
                                Refusal::UntrackedWouldBeRemoved
                            }
                            checkout::LocalChangeKind::WouldLoseUntracked => {
                                Refusal::WouldLoseUntrackedFiles
                            }
                            other => panic!("unknown kind of local change {other:?}"),
                        };
                        (refusal, change.path.to_string())
                    })
                    .collect(),
            ),
            Err(checkout::Error::Unmerged) => CheckoutResult::Unmerged,
            Err(checkout::Error::Unsupported(message)) => CheckoutResult::Unsupported(message),
            Err(err) => CheckoutResult::Error(err.to_string()),
        }
    }

    fn push_all(&self, repo: &Path, request: &PushRequest) -> PushReport {
        let id = |hex: &str| gix::ObjectId::from_hex(hex.as_bytes()).expect("valid object id");
        let updates = request
            .updates
            .iter()
            .map(|update| push::Update {
                local: update.local.as_deref().map(id),
                remote_ref: update
                    .remote_ref
                    .as_str()
                    .try_into()
                    .expect("valid ref name"),
                expect: match &update.expect {
                    Expect::FastForward => push::Expect::FastForward,
                    Expect::Absent => push::Expect::Absent,
                    Expect::Force => push::Expect::Force,
                    Expect::Exactly(old) => push::Expect::Exactly(id(old)),
                },
            })
            .collect();
        let root: std::sync::Arc<gix::progress::tree::Root> = gix::progress::tree::root::Options {
            message_buffer_capacity: 10_000,
            ..Default::default()
        }
        .into();
        let mut progress = root.add_child("push");
        // Like the git CLI when its output is not a terminal, ask the remote for no progress.
        let result = run_gitperoxide(
            repo,
            &request.remote,
            updates,
            |prepare| {
                let prepare = match &request.ca_file {
                    Some(ca_file) => prepare.with_http_client(tls::client_trusting(ca_file)),
                    None => prepare,
                };
                prepare
                    .with_credential_helpers()
                    .atomic(request.atomic)
                    .push_options(request.push_options.iter().map(String::as_str))
                    .quiet(true)
            },
            &mut progress,
        );
        let mut messages = Vec::new();
        root.copy_messages(&mut messages);
        let remote_messages = messages
            .iter()
            .filter_map(|message| message.message.strip_prefix("remote: "))
            .map(str::to_owned)
            .collect();
        let failed = |error: &push::Error| match error {
            push::Error::Authentication(_) => PushResult::AuthenticationError(error.to_string()),
            _ => PushResult::Error(error.to_string()),
        };
        let without_result = |error: &push::Error| vec![failed(error); request.updates.len()];
        let results = |destination: &push::Destination| match &destination.error {
            Some(error) if destination.updates.is_empty() => without_result(error),
            error => destination
                .updates
                .iter()
                .map(|update| match (&update.status, error) {
                    (push::Status::Failed, Some(error)) => failed(error),
                    (status, _) => map_status(status),
                })
                .collect(),
        };
        let destinations = match result {
            Ok(outcome) => outcome.destinations.iter().map(results).collect(),
            Err(failure) if failure.destinations.is_empty() => {
                vec![without_result(&failure.error)]
            }
            Err(failure) => failure
                .destinations
                .iter()
                .map(results)
                .chain(
                    failure
                        .not_tried
                        .iter()
                        .map(|_| without_result(&failure.error)),
                )
                .collect(),
        };
        PushReport {
            destinations,
            remote_messages,
        }
    }
}

fn map_status(status: &push::Status) -> PushResult {
    use push::Rejection as R;
    match status {
        push::Status::Ok => PushResult::Ok,
        push::Status::UpToDate => PushResult::UpToDate,
        push::Status::Rejected(rejection) => PushResult::Rejected(match rejection {
            R::Stale => Rejection::Stale,
            R::Remote(reason) => Rejection::Remote(reason.clone()),
            R::NonFastForward => Rejection::NonFastForward,
            R::FetchFirst => Rejection::FetchFirst,
            R::AlreadyExists => Rejection::AlreadyExists,
            R::NeedsForce => Rejection::NeedsForce,
            R::DeletesNotSupported => Rejection::DeletesNotSupported,
            R::AtomicPushFailed => Rejection::AtomicPushFailed,
            R::NotReported => Rejection::NotReported,
            other => Rejection::Other(format!("{other:?}")),
        }),
        other => PushResult::Error(format!("unknown status {other:?}")),
    }
}

/// Open `repo` without reading the environment or global configuration, as the tests require.
pub fn open(repo: &Path) -> gix::Repository {
    gix::open_opts(repo, gix::open::Options::isolated()).expect("open repository")
}

/// Check out `target` (a hexadecimal object id) into `repo` with gitperoxide, for scenarios that
/// check gitperoxide's own errors. With `interrupted`, the interrupt flag is set from the start.
pub fn checkout_with_gitperoxide(
    repo: &Path,
    target: &str,
    mode: Mode,
    interrupted: bool,
) -> Result<checkout::Outcome, checkout::Error> {
    let repo = open(repo);
    let target = gix::ObjectId::from_hex(target.as_bytes()).expect("valid object id");
    let mode = match mode {
        Mode::Safe => checkout::Mode::Safe,
        Mode::Force => checkout::Mode::Force,
    };
    let interrupt = AtomicBool::new(interrupted);
    checkout::tree(&repo, target, mode).execute(&mut gix::progress::Discard, &interrupt)
}

/// Push `updates` with gitperoxide, for scenarios that check gitperoxide's own errors.
pub fn push_with_gitperoxide(
    repo: &Path,
    remote: &Remote,
    updates: Vec<push::Update>,
) -> Result<push::Outcome, push::Failure> {
    run_gitperoxide(
        repo,
        remote,
        updates,
        |prepare| prepare,
        &mut gix::progress::Discard,
    )
}

/// Push `updates` with gitperoxide, after `configure` adjusted the push.
///
/// Proxies are disabled, since the test server runs on the loopback interface; `configure` may
/// replace the HTTP client configuration, and should disable them too. The suite's crypto
/// provider is installed first.
pub fn run_gitperoxide(
    repo: &Path,
    remote: &Remote,
    updates: Vec<push::Update>,
    configure: impl FnOnce(push::Prepare<'_>) -> push::Prepare<'_>,
    progress: &mut dyn gix::DynNestedProgress,
) -> Result<push::Outcome, push::Failure> {
    tls::install_crypto_provider();
    let repo = open(repo);
    let prepare = match remote {
        Remote::Named(name) => push::prepare(&repo, name.as_str().into()),
        Remote::Url(url) => push::prepare_url(&repo, url.as_str().into()),
    };
    let mut prepare = prepare.with_http_client(Box::new(|builder| Ok(builder.no_proxy())));
    for update in updates {
        prepare = prepare.update(update);
    }
    let prepare = configure(prepare);
    let interrupt = AtomicBool::new(false);
    prepare.execute(progress, &interrupt)
}

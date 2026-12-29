//! [`switch()`](super::switch()) and [`detach()`](super::detach()): the checkout of a commit's
//! tree, followed by the update of `HEAD` and its reflog, as `git switch` does.
//!
//! Everything that may refuse runs before the first change: the target, the configuration, the
//! state of the worktree and of the other worktrees, the reflog, and hooks. `HEAD` is locked next,
//! then the engine checks and checks out the tree under the index lock, and only then is the
//! reflog line appended and `HEAD` updated, while it is still locked.

use std::path::Path;
use std::sync::atomic::AtomicBool;

use gix::bstr::{BString, ByteSlice};
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
use gix::refs::{FullName, FullNameRef, Target};

use super::{Error, Mode, Operation, Outcome};
use crate::ref_update::{MAX_REFS_READ, lock_timeouts};
use crate::reflog;
use crate::worktrees::{self, Incomplete};

/// What `HEAD` is moved to.
pub(super) enum Goal {
    /// The branch, which `HEAD` then refers to.
    Branch(FullName),
    /// The commit, or a tag that leads to one, which `HEAD` then holds.
    Detach(gix::ObjectId),
}

/// The files that git removes from the git directory after a switch (`remove_branch_state`).
pub(crate) const BRANCH_STATE: [&str; 5] = [
    "MERGE_LABELS",
    "MERGE_MSG",
    "MERGE_MODE",
    "MERGE_RR",
    "SQUASH_MSG",
];

pub(super) fn run(
    repo: &gix::Repository,
    goal: Goal,
    (mode, run_filters): (Mode, bool),
    skip_hooks: bool,
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<Outcome, Error> {
    let workdir = repo.workdir().ok_or(Error::NoWorktree)?.to_owned();
    let config = repo.config_snapshot();
    let git_dir = repo.git_dir();

    let target = resolve_target(repo, &goal)?;
    // git fails as it reads such a key, before it changes anything, whatever it writes.
    let identity =
        reflog::IdentityConfig::from_config(config.plumbing()).map_err(Error::Unsupported)?;
    // git reads it with the configuration too, whether it writes a reflog line or not.
    let policy = reflog::Policy::from_config(&config, false).map_err(Error::Unsupported)?;
    let head = read_head(repo)?;
    let head_tree = head_tree(repo, &head)?;

    check_operations(git_dir)?;
    if let Goal::Branch(branch) = &goal {
        check_worktrees(repo, branch.as_ref(), target.branch_end.as_ref())?;
    }
    for name in ["AUTO_MERGE", "MERGE_AUTOSTASH"] {
        if exists(&git_dir.join(name))? {
            return Err(Error::Unsupported(format!(
                "{name} in the git directory, which git removes or turns into a stash entry as a \
                 ref"
            )));
        }
    }
    if let (Goal::Branch(_), Some(old), None) = (&goal, &head.end, head.value)
        && old.as_bstr().starts_with(b"refs/heads/")
    {
        let log = reflog::path(repo, old.as_bstr()).map_err(Error::Unsupported)?;
        if exists(&log)? {
            return Err(Error::Unsupported(format!(
                "the reflog of the unborn branch {old}, which git removes"
            )));
        }
    }

    // Detaching to the value `HEAD` has changes neither `HEAD` nor its reflog, as with git. The
    // transaction is prepared all the same, which fails if it cannot take `HEAD.lock`, as git
    // fails; gix releases the lock at once there, since the edit changes nothing.
    let same_value = matches!(
        (&goal, &head.raw),
        (Goal::Detach(_), Target::Object(id)) if *id == target.commit
    );
    let moves = !same_value;
    let line = if moves {
        let exists = reflog::check_place(&git_dir.join("logs"), "HEAD".into())
            .map_err(Error::Unsupported)?;
        let create = policy.creates("HEAD".into());
        if create || exists {
            let committer = reflog::Committer::resolve(&identity).map_err(Error::Unsupported)?;
            let path = reflog::path(repo, "HEAD".into()).map_err(Error::Unsupported)?;
            // The names go in as their bytes, as git writes them, UTF-8 or not.
            let mut message = BString::from("checkout: moving from ");
            message.extend_from_slice(&old_name(repo, &head));
            message.extend_from_slice(b" to ");
            message.extend_from_slice(&target.message_name);
            Some((path, create, committer, message))
        } else {
            None
        }
    } else {
        None
    };

    // The transaction writes no reflog: gix would leave out lines that git writes, so the line is
    // appended here.
    let mut store = repo.refs.clone();
    store.write_reflog = gix::refs::store::WriteReflog::Disable;
    let (ref_lock, packed_lock) = lock_timeouts(&config).map_err(Error::Unsupported)?;
    if !skip_hooks {
        super::check_hooks(
            repo,
            &[
                "post-index-change",
                "reference-transaction",
                "post-checkout",
            ],
        )?;
    }
    let edit = RefEdit {
        change: Change::Update {
            log: LogChange {
                mode: RefLog::AndReference,
                force_create_reflog: false,
                message: BString::default(),
            },
            expected: PreviousValue::MustExistAndMatch(head.raw.clone()),
            new: target.head.clone(),
        },
        name: "HEAD".try_into().expect("HEAD is a valid ref name"),
        deref: false,
    };
    let transaction = store
        .transaction()
        .prepare([edit], ref_lock, packed_lock)
        .map_err(Error::boxed(Error::Head))?;
    // gix compared the content of `HEAD` with what was read before, once it held the lock; git
    // reads the value of the branch it refers to under the lock too, for the reflog line. A
    // value that changed since the checks stops the switch.
    let now = read_head(repo)?;
    if now.end != head.end || now.value != head.value {
        return Err(Error::Head(
            "HEAD led elsewhere when it was locked than when it was checked".into(),
        ));
    }

    // A filter process gets the branch and the commit, as `git switch` sends them.
    let filters = super::engine::Filters {
        run: run_filters,
        metadata: super::filter::Metadata {
            ref_name: match &goal {
                Goal::Branch(branch) => Some(branch.as_bstr().to_owned()),
                Goal::Detach(_) => None,
            },
            treeish: Some(target.commit),
        },
    };
    // An error of the engine drops the transaction, which leaves `HEAD` as it was.
    let outcome = super::run_engine(
        repo,
        &workdir,
        super::Start::Tree(head_tree),
        target.tree,
        (mode, filters),
        progress,
        should_interrupt,
    )?;

    if moves {
        if let Some((path, create, committer, message)) = line {
            let old = head
                .value
                .unwrap_or_else(|| gix::ObjectId::null(repo.object_hash()));
            let line = reflog::line(&old, &target.logged, &committer, message.as_bstr());
            if let Err(err) = reflog::append(&path, create, &line) {
                return Err(Error::HeadNotUpdated {
                    outcome,
                    source: err.into(),
                });
            }
        }
        if let Err(err) = transaction.commit(None) {
            return Err(Error::HeadNotUpdated {
                outcome,
                source: err.into(),
            });
        }
    } else {
        drop(transaction);
    }

    // As git, which warns where a file cannot be removed.
    for name in BRANCH_STATE {
        let _ = std::fs::remove_file(git_dir.join(name));
    }
    Ok(outcome)
}

/// What the target of a switch is.
struct Resolved {
    /// The value of `HEAD` after the switch.
    head: Target,
    /// The commit `HEAD` leads to after the switch.
    commit: gix::ObjectId,
    /// The tree of `commit`.
    tree: gix::ObjectId,
    /// The new value of the reflog line: the value of the branch, or the commit.
    logged: gix::ObjectId,
    /// The `<new>` of the reflog message: the short name of the branch, or the id as given.
    message_name: BString,
    /// For a branch, the ref that its symbolic refs lead to (the branch itself if it is not
    /// symbolic).
    branch_end: Option<FullName>,
}

fn resolve_target(repo: &gix::Repository, goal: &Goal) -> Result<Resolved, Error> {
    match goal {
        Goal::Branch(branch) => {
            let Some(short) = branch.as_bstr().strip_prefix(b"refs/heads/") else {
                return Err(Error::NotABranch(branch.clone()));
            };
            let Some(reference) = worktrees::find_ref(repo, branch.as_ref())? else {
                return Err(Error::NotABranch(branch.clone()));
            };
            // git cannot resolve a branch with too many symbolic refs either.
            let Ok((end, Some(value))) = follow(repo, reference) else {
                return Err(Error::NotABranch(branch.clone()));
            };
            let (commit, tree) = commit_and_tree(repo, value)?;
            Ok(Resolved {
                head: Target::Symbolic(branch.clone()),
                commit,
                tree,
                logged: value,
                message_name: short.into(),
                branch_end: Some(end.unwrap_or_else(|| branch.clone())),
            })
        }
        Goal::Detach(id) => {
            let (commit, tree) = commit_and_tree(repo, *id)?;
            Ok(Resolved {
                head: Target::Object(commit),
                commit,
                tree,
                logged: commit,
                message_name: id.to_string().into(),
                branch_end: None,
            })
        }
    }
}

/// The commit that `id` leads to through tags, and its tree.
pub(crate) fn commit_and_tree(
    repo: &gix::Repository,
    id: gix::ObjectId,
) -> Result<(gix::ObjectId, gix::ObjectId), Error> {
    let object = match repo.find_object(id) {
        Ok(object) => object,
        Err(err) if err.is_not_found() => return Err(Error::NotACommit(id)),
        Err(err) => return Err(Error::Objects(err.into())),
    };
    let object = object
        .peel_tags_to_end()
        .map_err(|_| Error::NotACommit(id))?;
    if object.kind != gix::object::Kind::Commit {
        return Err(Error::NotACommit(id));
    }
    let commit = object.into_commit();
    let tree = commit.tree_id().map_err(Error::boxed(Error::Objects))?;
    Ok((commit.id, tree.detach()))
}

/// `HEAD` as it is on disk, and what it leads to.
pub(crate) struct Head {
    /// The content of `HEAD`.
    pub(crate) raw: Target,
    /// The last ref of the symbolic refs from `HEAD`, which need not exist.
    pub(crate) end: Option<FullName>,
    /// The value `HEAD` leads to, if it is not unborn.
    pub(crate) value: Option<gix::ObjectId>,
}

pub(crate) fn read_head(repo: &gix::Repository) -> Result<Head, Error> {
    let head: &FullNameRef = "HEAD".try_into().expect("HEAD is a valid ref name");
    let reference = worktrees::find_ref(repo, head)?
        .ok_or_else(|| Error::Head("HEAD does not exist".into()))?;
    let raw = reference.target.clone();
    let (end, value) = follow(repo, reference)?;
    Ok(Head { raw, end, value })
}

/// The tree of the commit that `HEAD` leads to, or the empty tree if `HEAD` is unborn.
pub(crate) fn head_tree(repo: &gix::Repository, head: &Head) -> Result<gix::ObjectId, Error> {
    let Some(value) = head.value else {
        return Ok(gix::ObjectId::empty_tree(repo.object_hash()));
    };
    match commit_and_tree(repo, value) {
        Ok((_, tree)) => Ok(tree),
        Err(Error::NotACommit(id)) => Err(Error::Head(
            format!("HEAD leads to {id}, which does not lead to a commit").into(),
        )),
        Err(err) => Err(err),
    }
}

/// The `<old>` of the reflog message: the short name of the branch `HEAD` leads to, the commit it
/// leads to, or `(invalid)`, as git names it.
fn old_name(repo: &gix::Repository, head: &Head) -> BString {
    if let Some(short) = head
        .end
        .as_ref()
        .and_then(|end| end.as_bstr().strip_prefix(b"refs/heads/"))
    {
        return short.into();
    }
    head.value
        .and_then(|value| commit_and_tree(repo, value).ok())
        .map_or_else(
            || "(invalid)".into(),
            |(commit, _)| commit.to_string().into(),
        )
}

/// Follow the symbolic refs from `reference`: the last ref name it leads to (`None` if it is not
/// symbolic), and the value at the end (`None` if that ref does not exist).
fn follow(
    repo: &gix::Repository,
    mut reference: gix::refs::Reference,
) -> Result<(Option<FullName>, Option<gix::ObjectId>), Error> {
    let first = reference.name.clone();
    let mut end = None;
    // `reference` is the first ref read.
    for read in 1..=MAX_REFS_READ {
        match reference.target {
            Target::Object(id) => return Ok((end, Some(id))),
            Target::Symbolic(name) if read < MAX_REFS_READ => {
                let found = worktrees::find_ref(repo, name.as_ref())?;
                end = Some(name);
                match found {
                    Some(next) => reference = next,
                    None => return Ok((end, None)),
                }
            }
            Target::Symbolic(_) => break,
        }
    }
    Err(Error::Head(
        format!("{first} leads through more symbolic refs than git follows").into(),
    ))
}

/// Whether something is at `path`, without following a symbolic link there.
pub(crate) fn exists(path: &Path) -> Result<bool, Error> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(Error::Worktree(err)),
    }
}

/// Refuse an operation in progress in the worktree whose git directory is `git_dir`, as git's
/// `die_if_some_operation_in_progress` does, in the same order. The files are not read: a
/// `CHERRY_PICK_HEAD` or `REVERT_HEAD` that git cannot read, and a `sequencer/todo` that starts
/// with another command than `pick` or `revert`, which git lets pass, are refused too.
pub(crate) fn check_operations(git_dir: &Path) -> Result<(), Error> {
    let found = |name: &str| exists(&git_dir.join(name));
    let operation = if found("MERGE_HEAD")? {
        Some(Operation::Merge)
    } else if found("rebase-apply")? {
        Some(if found("rebase-apply/applying")? {
            Operation::Am
        } else {
            Operation::Rebase
        })
    } else if found("rebase-merge")? {
        Some(Operation::Rebase)
    } else if found("CHERRY_PICK_HEAD")? {
        Some(Operation::CherryPick)
    } else if found("REVERT_HEAD")? {
        Some(Operation::Revert)
    } else if found("sequencer/todo")? {
        Some(Operation::Sequencer)
    } else {
        None
    };
    match operation {
        Some(operation) => Err(Error::OperationInProgress(operation)),
        None => Ok(()),
    }
}

/// Refuse a branch that another worktree uses: has checked out (`HEAD` leads to it), rebases or
/// bisects, as git's `die_if_checked_out` finds it, also in worktrees whose directory is gone or
/// that are locked.
///
/// The names are compared before and after following the branch's symbolic refs (`end`), where
/// git compares the name as given. The main worktree is left out only if the configuration
/// explicitly says the repository is bare (`core.bare`).
fn check_worktrees(
    repo: &gix::Repository,
    branch: &FullNameRef,
    end: Option<&FullName>,
) -> Result<(), Error> {
    let others = worktrees::others(repo, Incomplete::Refuse)?;

    let short = branch
        .as_bstr()
        .strip_prefix(b"refs/heads/")
        .unwrap_or_default();
    let hex_name = short.len() >= 4 && short.iter().all(u8::is_ascii_hexdigit);
    for (git_dir, worktree) in others {
        let (names, hex_content) = worktrees::used_names(repo, &git_dir, Incomplete::Refuse)?;
        let used = names
            .iter()
            .any(|name| name == branch.as_bstr() || end.is_some_and(|end| name == end.as_bstr()));
        // git compares an id in these files abbreviated, at a length that depends on the
        // repository; a branch named like any abbreviation is refused.
        if used || (hex_content && hex_name) {
            return Err(Error::BranchInUse { worktree });
        }
    }
    Ok(())
}

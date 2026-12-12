//! [`switch()`](super::switch()) and [`detach()`](super::detach()): the checkout of a commit's
//! tree, followed by the update of `HEAD` and its reflog, as `git switch` does.
//!
//! Everything that may refuse runs before the first change: the target, the configuration, the
//! state of the worktree and of the other worktrees, and the reflog. `HEAD` is locked next, then
//! the engine checks and checks out the tree under the index lock, and only then is the reflog
//! line appended and `HEAD` updated, while it is still locked.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use gix::bstr::{BStr, BString, ByteSlice};
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
use gix::refs::{FullName, FullNameRef, Target};

use super::{Error, Mode, Operation, Outcome};
use crate::reflog;

/// What `HEAD` is moved to.
pub(super) enum Goal {
    /// The branch, which `HEAD` then refers to.
    Branch(FullName),
    /// The commit, or a tag that leads to one, which `HEAD` then holds.
    Detach(gix::ObjectId),
}

/// The files that git removes from the git directory after a switch (`remove_branch_state`).
const BRANCH_STATE: [&str; 4] = ["MERGE_MSG", "MERGE_MODE", "MERGE_RR", "SQUASH_MSG"];

/// The most refs read to resolve one ref, the first one included, as git's `SYMREF_MAXDEPTH`: a
/// chain of five symbolic refs cannot be resolved.
const MAX_REFS_READ: usize = 5;

pub(super) fn run(
    repo: &gix::Repository,
    goal: Goal,
    mode: Mode,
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
    let (ref_lock, packed_lock) = lock_timeouts(&config)?;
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

    // An error of the engine drops the transaction, which leaves `HEAD` as it was.
    let outcome = super::run_engine(
        repo,
        &workdir,
        Some(head_tree),
        target.tree,
        mode,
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
            let Some(reference) = find_ref(repo, branch.as_ref())? else {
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
fn commit_and_tree(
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
struct Head {
    /// The content of `HEAD`.
    raw: Target,
    /// The last ref of the symbolic refs from `HEAD`, which need not exist.
    end: Option<FullName>,
    /// The value `HEAD` leads to, if it is not unborn.
    value: Option<gix::ObjectId>,
}

fn read_head(repo: &gix::Repository) -> Result<Head, Error> {
    let head: &FullNameRef = "HEAD".try_into().expect("HEAD is a valid ref name");
    let reference =
        find_ref(repo, head)?.ok_or_else(|| Error::Head("HEAD does not exist".into()))?;
    let raw = reference.target.clone();
    let (end, value) = follow(repo, reference)?;
    Ok(Head { raw, end, value })
}

/// The tree of the commit that `HEAD` leads to, or the empty tree if `HEAD` is unborn.
fn head_tree(repo: &gix::Repository, head: &Head) -> Result<gix::ObjectId, Error> {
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

/// Find the ref `name` exactly, loose or packed.
fn find_ref(
    repo: &gix::Repository,
    name: &FullNameRef,
) -> Result<Option<gix::refs::Reference>, Error> {
    let found = repo
        .refs
        .try_find(name)
        .map_err(Error::boxed(Error::Head))?;
    // A partial name may be looked up below other prefixes too.
    Ok(found.filter(|reference| reference.name.as_ref() == name))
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
                let found = find_ref(repo, name.as_ref())?;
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
fn exists(path: &Path) -> Result<bool, Error> {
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
fn check_operations(git_dir: &Path) -> Result<(), Error> {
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
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let unreadable = |path: &Path, err: std::io::Error| {
        Error::Unsupported(format!(
            "the worktree administration file {} that cannot be read: {err}",
            path.display()
        ))
    };
    // gix may give the common directory of a linked worktree as `<its git dir>/../..`.
    let common = &canonical(repo.common_dir());
    let current = canonical(repo.git_dir());
    let mut others: Vec<(PathBuf, PathBuf)> = Vec::new();
    if *common != current && repo.config_snapshot().boolean("core.bare") != Some(true) {
        let worktree = match common.file_name() {
            Some(name) if name == ".git" => common.parent().unwrap_or(common),
            _ => common,
        };
        others.push((common.to_owned(), worktree.to_owned()));
    }
    let linked = common.join("worktrees");
    match std::fs::read_dir(&linked) {
        Ok(entries) => {
            for entry in entries {
                let dir = entry.map_err(|err| unreadable(&linked, err))?.path();
                // git follows a symbolic link to a directory there.
                let is_dir = match std::fs::metadata(&dir) {
                    Ok(metadata) => metadata.is_dir(),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                    Err(err) => return Err(unreadable(&dir, err)),
                };
                if !is_dir || canonical(&dir) == current {
                    continue;
                }
                let gitdir = dir.join("gitdir");
                let content = std::fs::read(&gitdir).map_err(|err| unreadable(&gitdir, err))?;
                let path = gix::path::from_bstr(content.trim().as_bstr())
                    .map_err(|err| unreadable(&gitdir, std::io::Error::other(err)))?;
                let path = dir.join(path);
                let worktree = path.parent().unwrap_or(&path).to_owned();
                others.push((dir, worktree));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(unreadable(&linked, err)),
    }

    let short = branch
        .as_bstr()
        .strip_prefix(b"refs/heads/")
        .unwrap_or_default();
    let hex_name = short.len() >= 4 && short.iter().all(u8::is_ascii_hexdigit);
    for (git_dir, worktree) in others {
        let (names, hex_content) = used_names(repo, &git_dir, &unreadable)?;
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

/// The branch names that the worktree whose git directory is `git_dir` uses: where its `HEAD`
/// leads, and the content of `rebase-merge/head-name`, `rebase-apply/head-name` and
/// `BISECT_START`, trimmed, as it is and below `refs/heads/`. Also whether one of these files
/// holds hexadecimal digits only.
fn used_names(
    repo: &gix::Repository,
    git_dir: &Path,
    unreadable: &dyn Fn(&Path, std::io::Error) -> Error,
) -> Result<(Vec<BString>, bool), Error> {
    let mut names = Vec::new();
    let head_path = git_dir.join("HEAD");
    let is_link = std::fs::symlink_metadata(&head_path)
        .map_err(|err| unreadable(&head_path, err))?
        .is_symlink();
    if is_link {
        // git reads it as a symbolic ref, to the branch the link points to.
        return Err(Error::Unsupported(format!(
            "the symbolic link {} of another worktree",
            head_path.display()
        )));
    }
    let head = std::fs::read(&head_path).map_err(|err| unreadable(&head_path, err))?;
    if let Some(name) = head.strip_prefix(b"ref:") {
        // Every name on the way is collected: git compares the last one it reaches, within the
        // refs it reads.
        let mut name = BString::from(name.trim());
        for _ in 1..MAX_REFS_READ {
            if !shared_ref(name.as_ref()) {
                // Resolved in the ref store of that worktree, which this one does not read.
                return Err(Error::Unsupported(format!(
                    "the HEAD of another worktree at {}, which leads to the ref {name} of that \
                     worktree",
                    git_dir.display()
                )));
            }
            names.push(name.clone());
            let Ok(full) = FullName::try_from(name.clone()) else {
                break;
            };
            match find_ref(repo, full.as_ref())? {
                Some(gix::refs::Reference {
                    target: Target::Symbolic(next),
                    ..
                }) => name = next.as_bstr().to_owned(),
                _ => break,
            }
        }
        names.push(name);
    }
    let hex_len = repo.object_hash().len_in_hex();
    let mut hex = false;
    for file in [
        "rebase-merge/head-name",
        "rebase-apply/head-name",
        "BISECT_START",
    ] {
        let path = git_dir.join(file);
        let content = match std::fs::read(&path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(unreadable(&path, err)),
        };
        let name = content.trim();
        if name.is_empty() {
            continue;
        }
        // git reads an id from the first digits, whatever follows them.
        hex |= name.iter().all(u8::is_ascii_hexdigit)
            || name
                .get(..hex_len)
                .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit));
        let mut below_heads = BString::from("refs/heads/");
        below_heads.extend_from_slice(name);
        names.push(name.into());
        names.push(below_heads);
    }
    Ok((names, hex))
}

/// Whether the ref `name` is shared by all worktrees, so that the ref store of this worktree
/// reads the same as that of another one.
fn shared_ref(name: &BStr) -> bool {
    name.starts_with(b"refs/")
        && !["refs/worktree/", "refs/bisect/", "refs/rewritten/"]
            .iter()
            .any(|prefix| name.starts_with(prefix.as_bytes()))
}

/// The lock timeouts of loose refs and of `packed-refs`, from `core.filesRefLockTimeout` and
/// `core.packedRefsTimeout`, as gix's own ref edits read them.
fn lock_timeouts(
    config: &gix::config::Snapshot<'_>,
) -> Result<(gix::lock::acquire::Fail, gix::lock::acquire::Fail), Error> {
    use gix::config::tree::Core;
    use gix::lock::acquire::Fail;
    use std::time::Duration;

    let refs = Core::FILES_REF_LOCK_TIMEOUT
        .try_into_lock_timeout(config.try_integer("core.filesRefLockTimeout"))
        .map_err(|_| Error::Unsupported("a core.filesRefLockTimeout that is not a number".into()))?
        .unwrap_or(Fail::AfterDurationWithBackoff(Duration::from_millis(100)));
    let packed = Core::PACKED_REFS_TIMEOUT
        .try_into_lock_timeout(config.try_integer("core.packedRefsTimeout"))
        .map_err(|_| Error::Unsupported("a core.packedRefsTimeout that is not a number".into()))?
        .unwrap_or(Fail::AfterDurationWithBackoff(Duration::from_millis(1000)));
    Ok((refs, packed))
}

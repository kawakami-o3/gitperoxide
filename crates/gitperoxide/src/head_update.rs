//! Moving `HEAD` with `ORIG_HEAD` and the reflogs, as git's merge and reset do.

use gix::bstr::BStr;
use gix::refs::file::Transaction;
use gix::refs::transaction::PreviousValue;
use gix::refs::{FullName, Target};

use crate::checkout;
use crate::lookup;
use crate::ref_update::{BoxError, Lines, Writer, check_name_conflicts};

/// Moves the branch that `HEAD` refers to, or a detached `HEAD`.
pub(crate) struct HeadUpdate<'repo> {
    repo: &'repo gix::Repository,
    writer: Writer<'repo>,
    /// The branch `HEAD` refers to; `None` if it is detached.
    branch: Option<FullName>,
    /// The content of `HEAD`.
    raw: Target,
    /// The value of `HEAD`; `None` if it is unborn.
    value: Option<gix::ObjectId>,
}

/// Why the ref to move could not be locked.
pub(crate) enum LockError {
    /// It, `HEAD` or `ORIG_HEAD` is locked or cannot be read, it conflicts with another ref, or it
    /// changed since it was read.
    Ref(BoxError),
    /// `HEAD` could not be read again.
    Head(checkout::Error),
}

/// Why [`HeadUpdate::reset()`] failed.
pub(crate) enum ResetError<T, E> {
    /// Nothing was changed.
    Lock(LockError),
    /// The work failed, and no ref was changed.
    Work(E),
    /// The work was done, but `ORIG_HEAD`, a reflog or the ref could not be written, although the
    /// refs were locked before.
    NotUpdated { done: T, source: BoxError },
}

/// The locked ref to move, and the locked `HEAD`.
pub(crate) struct Locked<'a> {
    /// Gives the ref the new value, if it gets one.
    transaction: Option<Transaction<'a, 'a>>,
    /// The locks of refs that keep their value, or stay unborn: `HEAD` if it refers to a branch,
    /// and the ref to move if it does not move.
    _locks: Vec<gix::lock::Marker>,
}

impl Locked<'_> {
    pub(crate) fn commit(self) -> Result<(), BoxError> {
        if let Some(transaction) = self.transaction {
            transaction.commit(None)?;
        }
        Ok(())
    }
}

/// The locked `ORIG_HEAD`, with its new value or to be removed.
struct OrigHead<'a> {
    lines: Option<Lines>,
    transaction: Transaction<'a, 'a>,
}

impl OrigHead<'_> {
    fn commit(self) -> Result<(), BoxError> {
        if let Some(lines) = self.lines {
            lines.append()?;
        }
        self.transaction.commit(None)?;
        Ok(())
    }
}

/// The branch that `head` refers to, or `None` if it is detached. The error tells why another ref
/// is not supported.
pub(crate) fn branch(head: &checkout::Head) -> Result<Option<FullName>, String> {
    match &head.raw {
        Target::Object(_) => Ok(None),
        Target::Symbolic(name) => {
            if head.end.as_ref() != Some(name) {
                return Err(
                    "HEAD refers to a symbolic ref, which git would follow to another branch"
                        .into(),
                );
            }
            if !name.as_bstr().starts_with(b"refs/heads/") {
                return Err(format!(
                    "HEAD refers to {}, which is not a branch",
                    name.as_bstr()
                ));
            }
            Ok(Some(name.clone()))
        }
    }
}

impl<'repo> HeadUpdate<'repo> {
    /// `branch` is that of `head` ([`branch()`]). The error says which setting cannot be used.
    pub(crate) fn new(
        repo: &'repo gix::Repository,
        head: &checkout::Head,
        branch: Option<FullName>,
    ) -> Result<Self, String> {
        Ok(HeadUpdate {
            repo,
            writer: Writer::new(repo)?,
            branch,
            raw: head.raw.clone(),
            value: head.value,
        })
    }

    /// Fail if a reflog line may have to be written and there is no committer for it.
    pub(crate) fn check_committer(&self) -> Result<(), String> {
        let Some(reason) = self.writer.committer_error() else {
            return Ok(());
        };
        let logged = self.writer.logs("HEAD".into())
            || self.writer.logs("ORIG_HEAD".into())
            || self
                .branch
                .as_ref()
                .is_some_and(|name| self.writer.logs(name.as_bstr()));
        if logged {
            Err(reason.to_owned())
        } else {
            Ok(())
        }
    }

    /// Write reflog lines with `time`, unless `GIT_COMMITTER_DATE` gives another.
    pub(crate) fn set_time(&mut self, time: &BStr) {
        self.writer.set_time(time);
    }

    pub(crate) fn branch(&self) -> Option<&FullName> {
        self.branch.as_ref()
    }

    pub(crate) fn value(&self) -> Option<gix::ObjectId> {
        self.value
    }

    /// The ref that moves: the branch, or a detached `HEAD`.
    fn moved(&self) -> FullName {
        self.branch
            .clone()
            .unwrap_or_else(|| FullName::try_from("HEAD").expect("HEAD is a valid ref name"))
    }

    /// Lock the ref to move, to set it to `new` once the lock is committed. Without `new`, `HEAD`
    /// has to be unborn and stays so.
    ///
    /// A `HEAD` that refers to a branch is locked too, so that nothing switches to another branch
    /// while the worktree is checked out. Like git where it updates a branch through `HEAD`, this
    /// locks `HEAD` first, so that the two never wait for each other.
    pub(crate) fn lock(&self, new: Option<gix::ObjectId>) -> Result<Locked<'_>, LockError> {
        let moved = self.moved();
        let mut locks = if self.branch.is_some() {
            self.writer.hold(&["HEAD".into()]).map_err(LockError::Ref)?
        } else {
            Vec::new()
        };
        let transaction = match new {
            Some(new) if self.value != Some(new) => {
                let expected = match self.value {
                    Some(value) => PreviousValue::MustExistAndMatch(Target::Object(value)),
                    None => {
                        check_name_conflicts(self.repo, &moved).map_err(LockError::Ref)?;
                        PreviousValue::MustNotExist
                    }
                };
                let transaction = self
                    .writer
                    .lock(&moved, Target::Object(new), expected)
                    .map_err(LockError::Ref)?;
                Some(transaction)
            }
            _ => {
                let held = self.writer.hold(&[moved.as_bstr()]);
                locks.extend(held.map_err(LockError::Ref)?);
                None
            }
        };
        let now = checkout::read_head(self.repo).map_err(LockError::Head)?;
        if now.raw != self.raw || now.value != self.value {
            return Err(LockError::Ref(
                "HEAD changed since it was read, before the ref to move was locked".into(),
            ));
        }
        Ok(Locked {
            transaction,
            _locks: locks,
        })
    }

    /// The reflog lines of a move to `new`: for the ref that moves and for `HEAD`. git does not
    /// write a ref whose value stays, but adds the line of `HEAD` if that refers to a branch.
    pub(crate) fn lines(&self, new: gix::ObjectId, message: &BStr) -> Result<Lines, BoxError> {
        let moved = self.moved();
        let mut logs: Vec<&BStr> = Vec::new();
        if self.value != Some(new) {
            logs.push(moved.as_bstr());
        }
        if self.branch.is_some() {
            logs.push("HEAD".into());
        }
        self.writer.lines(&logs, (self.value, new), message)
    }

    /// Move to `new` as git's reset does, with `work` done while the ref and `ORIG_HEAD` are
    /// locked: then `ORIG_HEAD` is set to the value that `HEAD` had, or removed if it was unborn.
    /// Without `new`, `HEAD` has to be unborn, and only the work is done.
    pub(crate) fn reset<T, E>(
        &self,
        new: Option<gix::ObjectId>,
        message: &str,
        work: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, ResetError<T, E>> {
        let locked = self.lock(new).map_err(ResetError::Lock)?;
        let prepared = new
            .map(|new| {
                Ok((
                    self.lines(new, message.into())?,
                    self.lock_orig_head_for_reset()?,
                ))
            })
            .transpose()
            .map_err(|err| ResetError::Lock(LockError::Ref(err)))?;
        let done = work().map_err(ResetError::Work)?;
        let Some((lines, orig_head)) = prepared else {
            return Ok(done);
        };
        let written = (|| -> Result<(), BoxError> {
            if let Some(orig_head) = orig_head {
                orig_head.commit()?;
            }
            lines.append()?;
            locked.commit()
        })();
        match written {
            Ok(()) => Ok(done),
            Err(source) => Err(ResetError::NotUpdated { done, source }),
        }
    }

    /// Lock `ORIG_HEAD` to set it to the value of `HEAD`, or to remove it if `HEAD` is unborn.
    /// `None` if there is nothing to remove, or if the commit of `HEAD` is missing, which git does
    /// not write either.
    fn lock_orig_head_for_reset(&self) -> Result<Option<OrigHead<'_>>, BoxError> {
        match self.value {
            Some(head) if !lookup::has(self.repo, head) => Ok(None),
            Some(head) => self
                .lock_orig_head(head, "reset: updating ORIG_HEAD")
                .map(Some),
            None => {
                let Some(old) = self.orig_head()? else {
                    return Ok(None);
                };
                let name = FullName::try_from("ORIG_HEAD")?;
                Ok(Some(OrigHead {
                    lines: None,
                    transaction: self.writer.lock_deletion(&name, old)?,
                }))
            }
        }
    }

    /// Set `ORIG_HEAD` to `head`, with a reflog line if its value changes.
    pub(crate) fn write_orig_head(
        &self,
        head: gix::ObjectId,
        message: &str,
    ) -> Result<(), BoxError> {
        self.lock_orig_head(head, message)?.commit()
    }

    fn lock_orig_head(&self, head: gix::ObjectId, message: &str) -> Result<OrigHead<'_>, BoxError> {
        let name = FullName::try_from("ORIG_HEAD")?;
        let old = self.orig_head()?;
        let lines = if old == Some(head) {
            None
        } else {
            Some(
                self.writer
                    .lines(&["ORIG_HEAD".into()], (old, head), message.into())?,
            )
        };
        let transaction = self
            .writer
            .lock(&name, Target::Object(head), PreviousValue::Any)?;
        Ok(OrigHead { lines, transaction })
    }

    /// The value of `ORIG_HEAD`, if it has one.
    fn orig_head(&self) -> Result<Option<gix::ObjectId>, BoxError> {
        let name = FullName::try_from("ORIG_HEAD")?;
        Ok(self
            .repo
            .refs
            .try_find(name.as_ref())?
            .filter(|reference| reference.name == name)
            .and_then(|reference| reference.target.try_id().map(ToOwned::to_owned)))
    }

    /// Delete the ref `name` of the worktree, such as `CHERRY_PICK_HEAD`, with its reflog, and
    /// return whether it was there. As with git, one that cannot be deleted stays.
    pub(crate) fn remove_ref(&self, name: &str) -> bool {
        let Ok(name) = FullName::try_from(name) else {
            return false;
        };
        let Ok(Some(reference)) = crate::worktrees::find_ref(self.repo, name.as_ref()) else {
            return false;
        };
        if let Target::Object(id) = reference.target {
            let _ = self.writer.delete(&[(name, id)], true);
        }
        true
    }

    /// Remove these files of the git directory. As with git, which warns, a file that cannot be
    /// removed does not fail the operation.
    pub(crate) fn remove_files(&self, names: &[&str]) {
        for name in names {
            let _ = std::fs::remove_file(self.repo.git_dir().join(name));
        }
    }
}

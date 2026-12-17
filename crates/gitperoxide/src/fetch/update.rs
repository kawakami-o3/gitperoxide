//! Changing the local refs after a fetch.

use std::collections::HashSet;
use std::sync::Arc;

use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::refs::{FullName, Target};

use super::map::{self, Mapping, RemoteRef};
use super::settings::Settings;
use super::{Error, PrunedRef, Rejection, Status, connected};
use crate::ref_update::{Conflict, Refs, Resolved, Writer, is_ancestor};
use crate::remote_config::FollowHead;
use crate::worktrees;

/// The refs that a fetch leaves alone because worktrees use them.
pub(super) struct InUse {
    /// Checked out, or used by a rebase or bisection.
    checked_out: HashSet<BString>,
    /// What `HEAD` of a bare repository leads to.
    bare_head: HashSet<BString>,
    ignore_case: bool,
}

impl InUse {
    pub(super) fn read(
        repo: &gix::Repository,
        refs: &Refs,
        ignore_case: bool,
    ) -> Result<InUse, worktrees::Error> {
        let mut in_use = InUse {
            checked_out: HashSet::new(),
            bare_head: HashSet::new(),
            ignore_case,
        };
        let mut git_dirs: Vec<_> = worktrees::others(repo)?
            .into_iter()
            .map(|(git_dir, _)| git_dir)
            .collect();
        if repo.workdir().is_some() {
            git_dirs.push(repo.git_dir().to_owned());
        } else if let Some(branch) = refs.head_branch() {
            in_use.bare_head.insert(in_use.key(branch.as_bstr()));
        }
        // The main worktree is not among the others if the repository is bare.
        if repo.workdir().is_some()
            && repo.config_snapshot().boolean("core.bare") == Some(true)
            && let (names, _) = worktrees::used_names(repo, repo.common_dir())?
        {
            let names: Vec<_> = names
                .iter()
                .map(|name| in_use.key(name.as_bstr()))
                .collect();
            in_use.bare_head.extend(names);
        }
        for git_dir in git_dirs {
            let (mut names, _) = worktrees::used_names(repo, &git_dir)?;
            names.extend(worktrees::refs_to_update(&git_dir)?);
            for name in names {
                let key = in_use.key(name.as_bstr());
                in_use.checked_out.insert(key);
            }
        }
        Ok(in_use)
    }

    /// Where the file system ignores case, writing `Main` changes the checked out `main`.
    fn key(&self, name: &BStr) -> BString {
        if self.ignore_case {
            name.to_str_lossy().to_lowercase().into()
        } else {
            name.to_owned()
        }
    }

    pub(super) fn is_checked_out(&self, name: &BStr) -> bool {
        self.checked_out.contains(&self.key(name))
    }

    fn is_bare_head(&self, name: &BStr) -> bool {
        self.bare_head.contains(&self.key(name))
    }
}

/// Fail if the fetch would store a ref that a worktree uses.
pub(super) fn check_not_checked_out(
    map: &[Mapping],
    refs: &Refs,
    in_use: &InUse,
) -> Result<(), Error> {
    for local in map.iter().filter_map(|mapping| mapping.local.as_ref()) {
        let end = refs.resolve(local).ok().map(|resolved| resolved.final_name);
        for name in [Some(local), end.as_ref()].into_iter().flatten() {
            if in_use.is_checked_out(name.as_bstr()) {
                return Err(Error::CheckedOut(name.as_bstr().to_owned()));
            }
        }
    }
    Ok(())
}

/// Changes the refs of one repository, and keeps `refs` as they are after each change.
pub(super) struct Updater<'a> {
    pub(super) repo: &'a gix::Repository,
    pub(super) refs: Refs,
    pub(super) writer: Writer<'a>,
    pub(super) in_use: InUse,
}

impl Updater<'_> {
    /// Fail if a reflog line is to be written and there is no committer for it, so that this is
    /// known before anything is received.
    pub(super) fn check_committer(
        &self,
        map: &[Mapping],
        settings: &Settings,
        remote_head: Option<&RemoteHead>,
    ) -> Result<(), Error> {
        let Some(reason) = self.writer.committer_error() else {
            return Ok(());
        };
        let head = self.refs.head_branch();
        let updates_logged = map.iter().any(|mapping| {
            let Some(Ok(resolved)) = mapping.local.as_ref().map(|name| self.refs.resolve(name))
            else {
                return false;
            };
            resolved.value != Some(mapping.id)
                && (self.writer.logs(resolved.final_name.as_bstr())
                    || resolved
                        .symbolic
                        .iter()
                        .any(|(name, _)| self.writer.logs(name.as_bstr()))
                    || (head.as_ref() == Some(&resolved.final_name)
                        && self.writer.logs("HEAD".into())))
        });
        let new_tags_logged =
            settings.follows_tags() && self.writer.logs("refs/tags/any-new-tag".into());
        let head_logged = remote_head.is_some_and(|head| {
            self.needs_remote_head(head) && self.writer.logs(head.name.as_bstr())
        });
        if updates_logged || new_tags_logged || head_logged {
            return Err(Error::Unsupported(reason.to_owned()));
        }
        Ok(())
    }

    /// Delete the refs that `map` no longer has.
    pub(super) fn prune(&mut self, settings: &Settings, map: &[Mapping]) -> Vec<PrunedRef> {
        map::stale(settings, &self.refs, map)
            .into_iter()
            .map(|(name, old)| {
                let error = self.delete(&name, old).err().map(Arc::new);
                PrunedRef { name, old, error }
            })
            .collect()
    }

    fn delete(&mut self, name: &FullName, old: ObjectId) -> Result<(), Error> {
        let short = name.as_bstr();
        if self.in_use.is_checked_out(short) {
            return Err(Error::CheckedOut(short.to_owned()));
        }
        if self.in_use.is_bare_head(short) {
            return Err(Error::Unsupported(format!(
                "removing '{short}', which HEAD points to"
            )));
        }
        // Where case is ignored, the file may be that of the other ref.
        if self.refs.conflict(short) == Some(Conflict::Case) {
            return Err(Error::Unsupported(format!(
                "removing '{short}' while there is a ref that differs only in case"
            )));
        }
        self.writer.delete(name, old).map_err(Error::Ref)?;
        self.refs.remove(short);
        Ok(())
    }

    /// Store `mapping`. Returns the value before, and what happened.
    pub(super) fn update(&mut self, mapping: &Mapping) -> (Option<ObjectId>, Status) {
        let Some(local) = &mapping.local else {
            return (None, Status::Fetched);
        };
        let resolved = match self.refs.resolve(local) {
            Ok(resolved) => resolved,
            Err(err) => return (None, Status::Failed(Arc::new(Error::Ref(err)))),
        };
        let status = self
            .try_update(mapping, &resolved)
            .unwrap_or_else(|err| Status::Failed(Arc::new(err)));
        (resolved.value, status)
    }

    fn try_update(&mut self, mapping: &Mapping, resolved: &Resolved) -> Result<Status, Error> {
        let new = mapping.id;
        let name = resolved.final_name.as_bstr();
        if resolved.value == Some(new) {
            return Ok(Status::UpToDate);
        }
        match self.refs.conflict(name) {
            Some(Conflict::Name) => return Ok(Status::Rejected(Rejection::NameConflict)),
            Some(Conflict::Case) => return Ok(Status::Rejected(Rejection::CaseConflict)),
            None => {}
        }
        let new_commit = connected::commit(self.repo, new);
        // A branch is a commit, not a tag that leads to one.
        if name.starts_with(b"refs/heads/") && new_commit != Some(new) {
            return Ok(Status::Rejected(Rejection::NotACommit));
        }
        let (status, what) = match resolved.value {
            None => (Status::New, storing(mapping.remote.as_bstr())),
            Some(_) if name.starts_with(b"refs/tags/") && self.is_readable(resolved) => {
                if !mapping.force {
                    return Ok(Status::Rejected(Rejection::TagExists));
                }
                (Status::Forced, "updating tag")
            }
            Some(old) => match (connected::commit(self.repo, old), new_commit) {
                (Some(old), Some(new)) => {
                    if is_ancestor(self.repo, old, new).map_err(Error::Objects)? {
                        (Status::FastForward, "fast-forward")
                    } else if mapping.force {
                        (Status::Forced, "forced-update")
                    } else {
                        return Ok(Status::Rejected(Rejection::NonFastForward));
                    }
                }
                _ => (Status::Forced, storing(mapping.remote.as_bstr())),
            },
        };
        self.writer
            .update(
                resolved,
                self.refs.head_branch().as_ref(),
                new,
                &format!("fetch: {what}"),
            )
            .map_err(Error::Ref)?;
        self.refs.insert(name, Target::Object(new));
        Ok(status)
    }

    /// Whether the object that the ref points to is there.
    fn is_readable(&self, resolved: &Resolved) -> bool {
        resolved.value.is_some_and(|id| self.repo.has_object(id))
    }

    fn needs_remote_head(&self, head: &RemoteHead) -> bool {
        match self.refs.get(head.name.as_bstr()) {
            None => true,
            Some(current) => head.overwrite && *current != Target::Symbolic(head.target.clone()),
        }
    }

    /// Make `refs/remotes/<name>/HEAD` point to the branch, if that was fetched. As in git, a
    /// failure does not make the fetch fail.
    pub(super) fn set_remote_head(&mut self, head: &RemoteHead) {
        let name = head.name.as_bstr();
        if !self.needs_remote_head(head) || self.refs.conflict(name).is_some() {
            return;
        }
        if self.refs.get(head.target.as_bstr()).is_none() {
            return;
        }
        let Some(value) = self
            .refs
            .resolve(&head.target)
            .ok()
            .and_then(|resolved| resolved.value)
        else {
            return;
        };
        let old = self.refs.get(name).cloned().map(|target| {
            let value = self
                .refs
                .resolve(&head.name)
                .ok()
                .and_then(|resolved| resolved.value);
            (target, value)
        });
        if self
            .writer
            .set_symbolic(&head.name, head.target.clone(), value, old, "fetch")
            .is_ok()
        {
            self.refs
                .insert(name, Target::Symbolic(head.target.clone()));
        }
    }
}

fn storing(remote: &BStr) -> &'static str {
    if remote.starts_with(b"refs/tags/") {
        "storing tag"
    } else if remote.starts_with(b"refs/heads/") {
        "storing head"
    } else {
        "storing ref"
    }
}

/// The ref that records the branch the remote's `HEAD` leads to.
pub(super) struct RemoteHead {
    name: FullName,
    target: FullName,
    overwrite: bool,
}

impl RemoteHead {
    pub(super) fn new(
        repo: &gix::Repository,
        remote: &crate::remote_config::Remote,
        settings: &Settings,
        remote_refs: &[RemoteRef],
    ) -> Option<RemoteHead> {
        // git changes `HEAD` itself here.
        if !settings.follows_head() || (remote.mirror && repo.is_bare()) {
            return None;
        }
        let branch = map::head_branch(remote_refs)?;
        let short = branch.strip_prefix(b"refs/heads/")?;
        let name = |last: &[u8]| {
            let name = [b"refs/remotes/", remote.name.as_bytes(), b"/", last].concat();
            FullName::try_from(BString::from(name)).ok()
        };
        Some(RemoteHead {
            name: name(b"HEAD")?,
            target: name(short)?,
            overwrite: settings.follow_head == FollowHead::Always,
        })
    }
}

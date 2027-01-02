//! Updating remote-tracking refs after the remote accepted an update.
//!
//! The refs and their reflogs are written as fetch writes them, with the identity and reflog
//! settings git uses.

use gix::bstr::BStr;
use gix::refs::FullName;

use super::Error;
use crate::ref_update::{Resolved, Writer, check_name_conflicts, resolve};

/// The reflog message git writes for remote-tracking refs updated by a push.
const REFLOG_MESSAGE: &str = "update by push";

/// The ref that `HEAD` leads to, if it is symbolic, followed to the end.
///
/// git reads `HEAD` one level only to decide whether to write its reflog, and passes over a
/// `HEAD` that leads to the updated ref through another symbolic ref, although its value changes.
/// Here, as in fetch, `HEAD` gets the line.
pub(super) fn head_branch(repo: &gix::Repository) -> Option<FullName> {
    let head = resolve(repo, "HEAD".into()).ok()?;
    (!head.symbolic.is_empty()).then_some(head.final_name)
}

/// The reflogs that get a line when the remote-tracking ref `resolved` is set to `new` (`Some`), or
/// deleted (`None`), besides the reflog of the ref that is changed.
fn other_logs<'a>(resolved: &'a Resolved, head: Option<&FullName>) -> Vec<&'a BStr> {
    let mut logs: Vec<&BStr> = resolved
        .symbolic
        .iter()
        .map(|(name, _)| name.as_bstr())
        .collect();
    if head == Some(&resolved.final_name) {
        logs.push("HEAD".into());
    }
    logs
}

/// Whether setting the remote-tracking ref `name` to `new` (`Some`), or deleting it (`None`),
/// writes a reflog line. True if that cannot be told.
pub(super) fn logs(
    repo: &gix::Repository,
    writer: &Writer<'_>,
    head: Option<&FullName>,
    name: &BStr,
    new: Option<gix::ObjectId>,
) -> bool {
    let Ok(resolved) = resolve(repo, name) else {
        return true;
    };
    let changes = new.is_some() && resolved.value != new;
    (changes && writer.logs(resolved.final_name.as_bstr()))
        || other_logs(&resolved, head)
            .into_iter()
            .any(|log| writer.logs(log))
}

/// Point the remote-tracking ref `name` at `new`.
///
/// If it has that value already, the ref and its reflog are left alone, and the symbolic refs
/// leading to it and `HEAD` get a line, as git writes them.
pub(crate) fn update(
    repo: &gix::Repository,
    writer: &Writer<'_>,
    name: &BStr,
    new: gix::ObjectId,
) -> Result<(), Error> {
    let resolved = resolve(repo, name).map_err(Error::TrackingRef)?;
    let head = head_branch(repo);
    if resolved.value == Some(new) {
        let logs = other_logs(&resolved, head.as_ref());
        if logs.is_empty() {
            return Ok(());
        }
        // Like git, the refs are locked while the lines are written, in git's order: the
        // symbolic refs, the ref, `HEAD`. What was read is read again under the locks.
        let lines = writer
            .lines(&logs, (Some(new), new), REFLOG_MESSAGE.into())
            .map_err(Error::TrackingRef)?;
        let _locks = writer
            .hold(&lock_order(&resolved, &logs))
            .map_err(Error::TrackingRef)?;
        let now = resolve(repo, name).map_err(Error::TrackingRef)?;
        if now.value != Some(new) || other_logs(&now, head_branch(repo).as_ref()) != logs {
            return Err(Error::TrackingRef(
                format!("{name} changed while its reflog lines were written").into(),
            ));
        }
        return lines.append().map_err(|err| Error::TrackingRef(err.into()));
    }
    if resolved.value.is_none() {
        check_name_conflicts(repo, &resolved.final_name).map_err(Error::TrackingRef)?;
    }
    writer
        .update(&resolved, head.as_ref(), new, REFLOG_MESSAGE)
        .map_err(Error::TrackingRef)
}

/// The refs to lock for writing `logs` for `resolved` without changing it, in git's order: the
/// symbolic refs, the ref, `HEAD`.
fn lock_order<'a>(resolved: &'a Resolved, logs: &[&'a BStr]) -> Vec<&'a BStr> {
    let mut order: Vec<&BStr> = logs.iter().copied().filter(|log| *log != "HEAD").collect();
    order.push(resolved.final_name.as_bstr());
    if logs.contains(&"HEAD".into()) {
        order.push("HEAD".into());
    }
    order
}

/// Delete the remote-tracking ref `name` after the remote deleted the ref it tracks.
///
/// Like git, a symbolic remote-tracking ref is kept and the ref at the end of its chain is deleted
/// with its reflog. Each symbolic ref, and `HEAD` if it leads to the deleted ref, gets a reflog
/// line with the null id as the new value and an empty message, as git writes.
pub(crate) fn delete(
    repo: &gix::Repository,
    writer: &Writer<'_>,
    name: &BStr,
) -> Result<(), Error> {
    let resolved = resolve(repo, name).map_err(Error::TrackingRef)?;
    let head = head_branch(repo);
    let logs = other_logs(&resolved, head.as_ref());
    let null = gix::ObjectId::null(repo.object_hash());
    let lines = if logs.is_empty() {
        None
    } else {
        Some(
            writer
                .lines(&logs, (resolved.value, null), "".into())
                .map_err(Error::TrackingRef)?,
        )
    };
    // As in git, the refs that get a line are locked while it is written, in git's order: the
    // symbolic refs, the ref, `HEAD`. What was read is read again under the locks, and the ref is
    // deleted after the lines are written.
    let symbolic: Vec<&BStr> = logs.iter().copied().filter(|log| *log != "HEAD").collect();
    let _symbolic = writer.hold(&symbolic).map_err(Error::TrackingRef)?;
    let deletion = match resolved.value {
        Some(value) => Some(
            writer
                .lock_deletion(&resolved.final_name, value)
                .map_err(Error::TrackingRef)?,
        ),
        None => None,
    };
    let _head = if logs.contains(&"HEAD".into()) {
        Some(writer.hold(&["HEAD".into()]).map_err(Error::TrackingRef)?)
    } else {
        None
    };
    let now = resolve(repo, name).map_err(Error::TrackingRef)?;
    if now.value != resolved.value || other_logs(&now, head_branch(repo).as_ref()) != logs {
        return Err(Error::TrackingRef(
            format!("{name} changed while it was deleted").into(),
        ));
    }
    if let Some(lines) = lines {
        lines
            .append()
            .map_err(|err| Error::TrackingRef(err.into()))?;
    }
    if let Some(deletion) = deletion {
        deletion
            .commit(None)
            .map_err(|err| Error::TrackingRef(err.into()))?;
    }
    Ok(())
}

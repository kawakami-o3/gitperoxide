//! Updating remote-tracking refs after the remote accepted an update.

use gix::bstr::ByteSlice;
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
use gix::remote::Direction;

use super::Error;

/// The reflog message git writes for remote-tracking refs updated by a push.
const REFLOG_MESSAGE: &str = "update by push";

/// Point the remote-tracking ref of `remote_ref` at `new`.
///
/// Only named remotes have remote-tracking refs; for a remote given only by URL nothing is done.
/// The remote-tracking ref is found by mapping `remote_ref` through the remote's fetch refspecs;
/// like git, only the first refspec that maps it is used.
pub(crate) fn update(
    remote: &gix::Remote<'_>,
    remote_ref: &gix::refs::FullNameRef,
    new: gix::ObjectId,
) -> Result<(), Error> {
    if remote.name().is_none() {
        return Ok(());
    }
    let specs = remote.refspecs(Direction::Fetch);
    let group =
        gix::refspec::MatchGroup::from_fetch_specs(specs.iter().map(gix::refspec::RefSpec::to_ref));
    let item = gix::refspec::match_group::Item {
        full_ref_name: remote_ref.as_bstr(),
        target: Some(new.as_ref()),
        object: None,
    };
    let outcome = group.match_lhs(std::iter::once(item));
    // Mappings of refspecs naming an object id come first; they do not name the ref.
    let Some(local) = outcome
        .mappings
        .into_iter()
        .filter(|mapping| mapping.item_index.is_some())
        .find_map(|mapping| mapping.rhs)
    else {
        return Ok(());
    };
    let name: gix::refs::FullName = local
        .as_ref()
        .as_bstr()
        .try_into()
        .map_err(|err: gix::validate::reference::name::Error| Error::TrackingRef(err.into()))?;
    let edit = RefEdit {
        change: Change::Update {
            log: LogChange {
                mode: RefLog::AndReference,
                force_create_reflog: false,
                message: REFLOG_MESSAGE.into(),
            },
            expected: PreviousValue::Any,
            new: gix::refs::Target::Object(new),
        },
        name,
        deref: false,
    };
    // git writes the reflog entry even when no identity is configured, using a fallback one.
    let mut repo = remote.repo().clone();
    repo.committer_or_set_generic_fallback()
        .map_err(|err| Error::TrackingRef(err.into()))?;
    repo.edit_reference(edit)
        .map_err(|err| Error::TrackingRef(err.into()))?;
    Ok(())
}

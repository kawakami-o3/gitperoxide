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
/// The remote-tracking ref is found by mapping `remote_ref` through the remote's fetch refspecs.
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
    let mut edits = Vec::new();
    for mapping in outcome.mappings {
        let Some(local) = mapping.rhs else { continue };
        let name: gix::refs::FullName =
            local.as_ref().as_bstr().try_into().map_err(
                |err: gix::validate::reference::name::Error| Error::TrackingRef(err.into()),
            )?;
        edits.push(RefEdit {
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
        });
    }
    if edits.is_empty() {
        return Ok(());
    }
    remote
        .repo()
        .edit_references(edits)
        .map_err(|err| Error::TrackingRef(err.into()))?;
    Ok(())
}

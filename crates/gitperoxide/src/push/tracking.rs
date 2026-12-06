//! Updating remote-tracking refs after the remote accepted an update.

use gix::bstr::ByteSlice;
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
use gix::remote::Direction;

use super::Error;

/// The reflog message git writes for remote-tracking refs updated by a push.
const REFLOG_MESSAGE: &str = "update by push";

/// How many symbolic refs are followed before giving up, as a guard against cycles.
const MAX_SYMBOLIC_DEPTH: usize = 5;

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
    let repo = remote.repo();
    // Like git, a symbolic remote-tracking ref is followed and the ref it points to is updated.
    let mut target_name = name.clone();
    let mut deref = false;
    for _ in 0..MAX_SYMBOLIC_DEPTH {
        let Some(existing) = repo
            .try_find_reference(target_name.as_ref())
            .map_err(|err| Error::TrackingRef(err.into()))?
        else {
            check_name_conflicts(repo, &target_name)?;
            break;
        };
        match existing.target() {
            // Like git, leave a ref that already has the value alone, without a reflog entry.
            gix::refs::TargetRef::Object(id) if id == new.as_ref() => return Ok(()),
            gix::refs::TargetRef::Object(_) => break,
            gix::refs::TargetRef::Symbolic(next) => {
                deref = true;
                target_name = next.to_owned();
            }
        }
    }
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
        deref,
    };
    // git writes the reflog entry even when no identity is configured, using a fallback one.
    let mut repo = repo.clone();
    repo.committer_or_set_generic_fallback()
        .map_err(|err| Error::TrackingRef(err.into()))?;
    repo.edit_reference(edit)
        .map_err(|err| Error::TrackingRef(err.into()))?;
    Ok(())
}

/// Fail if creating `name` would conflict with an existing ref that is a directory of it or has it
/// as a directory (`a` and `a/b`), as git refuses.
///
/// Both loose refs and packed refs are checked. A gix 0.91 ref transaction detects such a conflict
/// with loose refs only, and would otherwise create `a/b` next to a packed `a`.
fn check_name_conflicts(repo: &gix::Repository, name: &gix::refs::FullName) -> Result<(), Error> {
    let conflict = |other: &[u8]| {
        Error::TrackingRef(
            format!(
                "cannot create '{}' because '{}' exists",
                name.as_bstr(),
                other.as_bstr()
            )
            .into(),
        )
    };
    let bytes = name.as_bstr().as_bytes();
    let slashes = bytes
        .iter()
        .enumerate()
        .filter(|(pos, byte)| **byte == b'/' && *pos > "refs".len())
        .map(|(pos, _)| pos);
    for pos in slashes {
        let prefix = &bytes[..pos];
        let Ok(prefix_name) = gix::refs::FullName::try_from(prefix.as_bstr()) else {
            continue;
        };
        if repo
            .try_find_reference(prefix_name.as_ref())
            .map_err(|err| Error::TrackingRef(err.into()))?
            .is_some()
        {
            return Err(conflict(prefix));
        }
    }
    let below = format!("{}/", name.as_bstr());
    let references = repo
        .references()
        .map_err(|err| Error::TrackingRef(err.into()))?;
    let mut iter = references
        .prefixed(below.as_str())
        .map_err(|err| Error::TrackingRef(err.into()))?;
    if let Some(existing) = iter.next() {
        let existing = existing.map_err(|err| Error::TrackingRef(err.into()))?;
        return Err(conflict(existing.name().as_bstr()));
    }
    Ok(())
}

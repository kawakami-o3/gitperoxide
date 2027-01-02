//! Looking for objects as git does: what another process adds is found at once, and a pack index
//! that cannot be read counts for objects that are not there, like no pack index.

use gix::odb::store::RefreshMode;

/// A copy of `repo` that looks for new packs whenever an object is missing.
///
/// gix does so only once a second by default, which would hide the objects that another process
/// just got or moved into a pack. Objects that the copy writes are not in the memory of `repo`, if
/// it keeps them there.
pub(crate) fn current(repo: &gix::Repository) -> gix::Repository {
    let mut repo = repo.clone();
    repo.objects.refresh = RefreshMode::AfterAllIndicesLoaded;
    repo
}

/// Whether the object `id` is there.
pub(crate) fn has(repo: &gix::Repository, id: impl AsRef<gix::oid>) -> bool {
    repo.has_object(id).unwrap_or(false)
}

/// The object `id`, if it is there.
pub(crate) fn try_find(
    repo: &gix::Repository,
    id: gix::ObjectId,
) -> gix::Result<Option<gix::Object<'_>>> {
    repo.try_find_object(id)
        .or_else(|err| missing(repo, id, err))
}

/// The kind of the object `id`, if it is there.
pub(crate) fn try_find_kind(
    repo: &gix::Repository,
    id: gix::ObjectId,
) -> gix::Result<Option<gix::object::Kind>> {
    match repo.try_find_header(id) {
        Ok(header) => Ok(header.map(|header| header.kind())),
        Err(err) => missing(repo, id, err),
    }
}

/// Keep `err` only if the object `id` itself is the reason for it.
fn missing<T>(
    repo: &gix::Repository,
    id: gix::ObjectId,
    err: gix::Error,
) -> gix::Result<Option<T>> {
    if has(repo, id) { Err(err) } else { Ok(None) }
}

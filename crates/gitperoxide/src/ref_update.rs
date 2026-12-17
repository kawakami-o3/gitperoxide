//! Parts of updating refs that pushes and fetches share.

use gix::bstr::{BStr, ByteSlice};

pub(crate) type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// A ref and the chain of symbolic refs leading from it to the ref holding a value.
pub(crate) struct Resolved {
    /// The ref.
    pub(crate) name: gix::refs::FullName,
    /// Each symbolic ref on the way, with the name it points to.
    pub(crate) symbolic: Vec<(gix::refs::FullName, gix::refs::FullName)>,
    /// The ref at the end of the chain, which may not exist.
    pub(crate) final_name: gix::refs::FullName,
    /// The value of the final ref, if it exists.
    pub(crate) value: Option<gix::ObjectId>,
}

/// Follow the ref `name` to the ref holding its value.
///
/// Like git, a symbolic ref is followed however long the chain is.
pub(crate) fn resolve(repo: &gix::Repository, name: &BStr) -> Result<Resolved, BoxError> {
    let name: gix::refs::FullName = name.try_into()?;

    let mut symbolic = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut current = name.clone();
    let value = loop {
        if !seen.insert(current.clone()) {
            return Err(format!("symbolic refs from '{}' form a cycle", name.as_bstr()).into());
        }
        let Some(existing) = repo.try_find_reference(current.as_ref())? else {
            break None;
        };
        match existing.target() {
            gix::refs::TargetRef::Object(id) => break Some(id.to_owned()),
            gix::refs::TargetRef::Symbolic(next) => {
                let next = next.to_owned();
                symbolic.push((current, next.clone()));
                current = next;
            }
        }
    };
    Ok(Resolved {
        name,
        symbolic,
        final_name: current,
        value,
    })
}

/// Fail if creating `name` would conflict with an existing ref that is a directory of it or has it
/// as a directory (`a` and `a/b`), as git refuses.
///
/// Both loose refs and packed refs are checked. A gix 0.91 ref transaction detects such a conflict
/// with loose refs only, and would otherwise create `a/b` next to a packed `a`.
pub(crate) fn check_name_conflicts(
    repo: &gix::Repository,
    name: &gix::refs::FullName,
) -> Result<(), BoxError> {
    let conflict = |other: &[u8]| -> BoxError {
        format!(
            "cannot create '{}' because '{}' exists",
            name.as_bstr(),
            other.as_bstr()
        )
        .into()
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
        if repo.try_find_reference(prefix_name.as_ref())?.is_some() {
            return Err(conflict(prefix));
        }
    }
    let below = format!("{}/", name.as_bstr());
    let references = repo.references()?;
    let mut iter = references.prefixed(below.as_str())?;
    if let Some(existing) = iter.next() {
        let existing = existing?;
        return Err(conflict(existing.name().as_bstr()));
    }
    Ok(())
}

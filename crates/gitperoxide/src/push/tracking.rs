//! Updating remote-tracking refs after the remote accepted an update.

use gix::bstr::{BStr, ByteSlice};
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

use super::Error;

/// The reflog message git writes for remote-tracking refs updated by a push.
const REFLOG_MESSAGE: &str = "update by push";

/// The most symbolic refs a gix 0.91 ref transaction follows for a `deref` edit. It stops after
/// five rounds as a guard against cycles, and each round follows one symbolic ref.
const GIX_DEREF_LIMIT: usize = 4;

/// A remote-tracking ref and the chain of symbolic refs leading from it to the ref holding a value.
struct Resolved {
    /// The remote-tracking ref.
    name: gix::refs::FullName,
    /// Each symbolic ref on the way, with the name it points to.
    symbolic: Vec<(gix::refs::FullName, gix::refs::FullName)>,
    /// The ref at the end of the chain, which may not exist.
    final_name: gix::refs::FullName,
    /// The value of the final ref, if it exists.
    value: Option<gix::ObjectId>,
}

/// Follow the remote-tracking ref `name` to the ref holding its value.
///
/// Like git, a symbolic remote-tracking ref is followed however long the chain is.
fn resolve(repo: &gix::Repository, name: &BStr) -> Result<Resolved, Error> {
    let name: gix::refs::FullName = name
        .try_into()
        .map_err(|err: gix::validate::reference::name::Error| Error::TrackingRef(err.into()))?;

    let mut symbolic = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut current = name.clone();
    let value = loop {
        if !seen.insert(current.clone()) {
            return Err(Error::TrackingRef(
                format!("symbolic refs from '{}' form a cycle", name.as_bstr()).into(),
            ));
        }
        let Some(existing) = repo
            .try_find_reference(current.as_ref())
            .map_err(|err| Error::TrackingRef(err.into()))?
        else {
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

/// Point the remote-tracking ref `name` at `new`.
pub(crate) fn update(repo: &gix::Repository, name: &BStr, new: gix::ObjectId) -> Result<(), Error> {
    let Resolved {
        name,
        symbolic,
        final_name,
        value: current_value,
    } = resolve(repo, name)?;
    if current_value.is_none() {
        check_name_conflicts(repo, &final_name)?;
    }
    let changes = current_value != Some(new);
    if !changes && symbolic.is_empty() {
        // Like git, leave a ref that already has the value alone, without a reflog entry.
        return Ok(());
    }
    let expected_final = match current_value {
        Some(id) => PreviousValue::MustExistAndMatch(gix::refs::Target::Object(id)),
        None => PreviousValue::MustNotExist,
    };
    let update = |name, mode, expected, deref| RefEdit {
        change: Change::Update {
            log: LogChange {
                mode,
                force_create_reflog: false,
                message: REFLOG_MESSAGE.into(),
            },
            expected,
            new: gix::refs::Target::Object(new),
        },
        name,
        deref,
    };
    let edits = if changes && symbolic.len() <= GIX_DEREF_LIMIT {
        // gix follows the chain itself and writes the reflog lines of the symbolic refs with the
        // previous value, as git does. The expected value moves to the final ref's edit.
        vec![update(name, RefLog::AndReference, expected_final, true)]
    } else {
        // When the value does not change, or the chain is longer than gix follows, each ref gets
        // its own edit. The reflog lines of the symbolic refs then record a zero previous value,
        // since gix 0.91 offers no way to set it for a reflog-only edit (KNOWN_ISSUES.md).
        let mut edits = Vec::new();
        if changes {
            edits.push(update(
                final_name,
                RefLog::AndReference,
                expected_final,
                false,
            ));
        }
        for (symref, next) in symbolic {
            edits.push(update(
                symref,
                RefLog::Only,
                PreviousValue::MustExistAndMatch(gix::refs::Target::Symbolic(next)),
                false,
            ));
        }
        edits
    };
    commit(repo, edits)
}

/// Delete the remote-tracking ref `name` after the remote deleted the ref it tracks.
///
/// Like git, a symbolic remote-tracking ref is kept and the ref at the end of its chain is deleted
/// with its reflog. Each symbolic ref gets a reflog line with the null id as the new value and an
/// empty message, as git writes; its previous value is recorded as zero, since gix 0.91 offers no
/// way to set it for a reflog-only edit (KNOWN_ISSUES.md).
pub(crate) fn delete(repo: &gix::Repository, name: &BStr) -> Result<(), Error> {
    let Resolved {
        symbolic,
        final_name,
        value,
        ..
    } = resolve(repo, name)?;
    let mut edits = Vec::new();
    if let Some(value) = value {
        // A `deref` deletion is not used: gix would delete the reflogs of the symbolic refs.
        edits.push(RefEdit {
            change: Change::Delete {
                expected: PreviousValue::MustExistAndMatch(gix::refs::Target::Object(value)),
                log: RefLog::AndReference,
            },
            name: final_name,
            deref: false,
        });
    }
    let null = gix::ObjectId::null(repo.object_hash());
    for (symref, next) in symbolic {
        edits.push(RefEdit {
            change: Change::Update {
                log: LogChange {
                    mode: RefLog::Only,
                    force_create_reflog: false,
                    message: "".into(),
                },
                expected: PreviousValue::MustExistAndMatch(gix::refs::Target::Symbolic(next)),
                new: gix::refs::Target::Object(null),
            },
            name: symref,
            deref: false,
        });
    }
    if edits.is_empty() {
        return Ok(());
    }
    commit(repo, edits)
}

fn commit(repo: &gix::Repository, edits: Vec<RefEdit>) -> Result<(), Error> {
    // git writes the reflog entry even when no identity is configured, using a fallback one.
    let mut repo = repo.clone();
    repo.committer_or_set_generic_fallback()
        .map_err(|err| Error::TrackingRef(err.into()))?;
    repo.edit_references(edits)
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

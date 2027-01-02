//! Which refs of the remote to fetch, and where to store them, as git's `get_ref_map` decides.

use std::collections::{BTreeMap, HashSet};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::refs::{FullName, Target};

use super::Error;
use super::settings::{Settings, all_tags};
use crate::ref_update::Refs;
use crate::remote_config::{Refspec, Tags, candidates};

/// A ref the remote listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteRef {
    pub(crate) name: BString,
    pub(crate) id: gix::ObjectId,
    /// What an annotated tag points to in the end.
    pub(crate) peeled: Option<gix::ObjectId>,
    /// The ref a symbolic ref points to.
    pub(crate) symbolic: Option<BString>,
}

impl RemoteRef {
    /// `None` for a symbolic ref without a value, as `HEAD` in an empty repository.
    pub(crate) fn new(reference: gix::protocol::handshake::Ref) -> Option<RemoteRef> {
        use gix::protocol::handshake::Ref;
        Some(match reference {
            Ref::Peeled {
                full_ref_name,
                tag,
                object,
            } => RemoteRef {
                name: full_ref_name,
                id: tag,
                peeled: Some(object),
                symbolic: None,
            },
            Ref::Direct {
                full_ref_name,
                object,
            } => RemoteRef {
                name: full_ref_name,
                id: object,
                peeled: None,
                symbolic: None,
            },
            Ref::Symbolic {
                full_ref_name,
                target,
                tag,
                object,
            } => RemoteRef {
                name: full_ref_name,
                id: tag.unwrap_or(object),
                peeled: tag.map(|_| object),
                symbolic: Some(target),
            },
            Ref::Unborn { .. } => return None,
        })
    }
}

/// A ref to fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mapping {
    /// The name of the remote's ref, or an object id that a refspec names.
    pub(crate) remote: BString,
    pub(crate) id: gix::ObjectId,
    /// Where to store it. `None` if it is only recorded in `FETCH_HEAD`.
    pub(crate) local: Option<FullName>,
    /// Whether the refspec allows updates that are not fast-forwards.
    pub(crate) force: bool,
    pub(crate) fetch_head: InFetchHead,
}

/// Whether and how a ref is written to `FETCH_HEAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InFetchHead {
    /// As to be merged, if it leads to a commit.
    Merge,
    NotForMerge,
    /// Not at all, as it is there for another mapping: this one updates a remote-tracking ref in
    /// addition.
    No,
}

/// The prefixes of the refs to ask the remote for. It may list others too.
pub(crate) fn prefixes(settings: &Settings) -> Vec<BString> {
    let mut prefixes = Vec::new();
    for refspec in &settings.refspecs {
        if refspec.negative || refspec.object_id.is_some() {
            continue;
        }
        match refspec.source.split_once_str("*") {
            Some((before, _)) if refspec.pattern => prefixes.push(before.into()),
            _ => prefixes.extend(candidates(source(refspec))),
        }
    }
    prefixes.extend(settings.merge.names.iter().cloned());
    if prefixes.is_empty() || settings.follows_head() {
        prefixes.push("HEAD".into());
    }
    if settings.tags != Tags::None {
        prefixes.push("refs/tags/".into());
    }
    prefixes
}

/// The ref a refspec without a pattern names. An empty name is `HEAD`.
fn source(refspec: &Refspec) -> &BStr {
    if refspec.source.is_empty() {
        "HEAD".into()
    } else {
        refspec.source.as_bstr()
    }
}

/// Find what to fetch. Tags that follow are added for what is there, as `has_object` tells, and
/// for what this fetch gets. Without `has_object`, they are left for [`following_tags()`].
pub(crate) fn build(
    remote_refs: &[RemoteRef],
    settings: &Settings,
    refs: &Refs,
    object_hash: gix::hash::Kind,
    has_object: Option<&dyn Fn(&gix::oid) -> bool>,
) -> Result<Vec<Mapping>, Error> {
    let mut map = Vec::new();
    if settings.refspecs.is_empty() && settings.merge.names.is_empty() {
        let head = find(remote_refs, "HEAD".into()).ok_or_else(|| missing("HEAD".into(), None))?;
        map.push(Mapping {
            remote: head.name.clone(),
            id: head.id,
            local: None,
            force: false,
            fetch_head: InFetchHead::Merge,
        });
    }
    for (index, refspec) in settings.refspecs.iter().enumerate() {
        add(&mut map, remote_refs, refspec, refs)?;
        if index == 0
            && settings.tracking.is_none()
            && !settings.merge.configured
            && !refspec.pattern
            && let Some(first) = map.first_mut()
        {
            first.fetch_head = InFetchHead::Merge;
        }
    }
    let mut tracked = Vec::new();
    if let Some(tracking) = &settings.tracking {
        for mapping in &mut map {
            mapping.fetch_head = InFetchHead::Merge;
        }
        tracked = also_stored(&map, tracking, refs)?;
    }
    for name in &settings.merge.names {
        let names = candidates(name.as_bstr());
        if let Some(mapping) = map.iter_mut().find(|entry| names.contains(&entry.remote)) {
            mapping.fetch_head = InFetchHead::Merge;
        } else if let Some(found) = find(remote_refs, name.as_bstr()) {
            // It is fetched for the merge even if no refspec stores it. A name the remote does
            // not have is found by what reads FETCH_HEAD.
            map.push(Mapping {
                remote: found.name.clone(),
                id: found.id,
                local: None,
                force: false,
                fetch_head: InFetchHead::Merge,
            });
        }
    }
    if settings.tags == Tags::All {
        add(&mut map, remote_refs, &all_tags(object_hash), refs)?;
    } else if settings.follows_tags()
        && let Some(has_object) = has_object
    {
        let fetched: HashSet<gix::ObjectId> = map.iter().map(|mapping| mapping.id).collect();
        let tags = following_tags(remote_refs, settings, refs, &map, has_object, &fetched, &[]);
        map.extend(tags);
    }
    // After all others, which have precedence where two are stored as the same ref.
    map.extend(tracked);
    map.retain(|mapping| !is_excluded(settings, mapping.remote.as_bstr()));
    let mut map = without_duplicates(map)?;
    use_stored_spelling(&mut map, refs);
    Ok(map)
}

/// The remote's tags that are not in `map` and point, directly or in the end, to an object that is
/// there, as `has_object` tells, or is in `fetched`. Sorted by name. Those that exist are left out,
/// unless their object is missing or they are among `pruned`, which are to be removed.
pub(crate) fn following_tags(
    remote_refs: &[RemoteRef],
    settings: &Settings,
    refs: &Refs,
    map: &[Mapping],
    has_object: &dyn Fn(&gix::oid) -> bool,
    fetched: &HashSet<gix::ObjectId>,
    pruned: &[(FullName, gix::ObjectId)],
) -> Vec<Mapping> {
    let pruned: HashSet<&BStr> = pruned.iter().map(|(name, _)| name.as_bstr()).collect();
    let mapped: HashSet<&BStr> = map
        .iter()
        .filter_map(|mapping| mapping.local.as_ref().map(FullName::as_bstr))
        .collect();
    let exists = |name: &BStr| {
        !pruned.contains(name)
            && refs
                .get(name)
                .is_some_and(|target| target.try_id().is_none_or(has_object))
    };
    let is_there = |id: &gix::oid| fetched.contains(id) || has_object(id);
    let mut tags: BTreeMap<&BStr, Mapping> = BTreeMap::new();
    for tag in remote_refs {
        let name = tag.name.as_bstr();
        if !name.starts_with(b"refs/tags/")
            || exists(name)
            || mapped.contains(name)
            || is_excluded(settings, name)
            || !(is_there(&tag.id) || tag.peeled.is_some_and(|id| is_there(&id)))
        {
            continue;
        }
        let Ok(local) = FullName::try_from(name) else {
            continue;
        };
        tags.entry(name).or_insert(Mapping {
            remote: tag.name.clone(),
            id: tag.id,
            local: Some(local),
            force: false,
            fetch_head: InFetchHead::NotForMerge,
        });
    }
    let mut tags: Vec<Mapping> = tags.into_values().collect();
    use_stored_spelling(&mut tags, refs);
    tags
}

fn is_excluded(settings: &Settings, name: &BStr) -> bool {
    settings
        .refspecs
        .iter()
        .any(|refspec| refspec.negative && refspec.matches(name))
}

fn missing(name: &BStr, destination: Option<&BString>) -> Error {
    let [name, _] = shown([name, destination.map_or("".into(), |name| name.as_bstr())]);
    Error::RefMap(format!("the remote has no ref '{name}'"))
}

/// `names` for an error message. A URL like `user:password@host/repo` reads as a refspec, and
/// messages must not show credentials, so none is shown if one has an `@`.
fn shown<const N: usize>(names: [&BStr; N]) -> [&BStr; N] {
    if names.iter().any(|name| name.contains(&b'@')) {
        names.map(|_| "<name>".into())
    } else {
        names
    }
}

/// Where `tracking` stores what is in `map`, in addition. What it names but `map` does not have is
/// not fetched.
fn also_stored(map: &[Mapping], tracking: &[Refspec], refs: &Refs) -> Result<Vec<Mapping>, Error> {
    let fetched: Vec<RemoteRef> = map
        .iter()
        .map(|mapping| RemoteRef {
            name: mapping.remote.clone(),
            id: mapping.id,
            peeled: None,
            symbolic: None,
        })
        .collect();
    let mut tracked = Vec::new();
    for refspec in tracking {
        let stores = refspec
            .destination
            .as_ref()
            .is_some_and(|name| !name.is_empty());
        let is_fetched = refspec.pattern
            || match refspec.object_id {
                Some(_) => fetched
                    .iter()
                    .any(|entry| entry.name.eq_ignore_ascii_case(&refspec.source)),
                None => find(&fetched, source(refspec)).is_some(),
            };
        if stores && is_fetched {
            add(&mut tracked, &fetched, refspec, refs)?;
        }
    }
    tracked.retain(|mapping| {
        !tracking
            .iter()
            .any(|refspec| refspec.negative && refspec.matches(mapping.remote.as_bstr()))
    });
    for mapping in &mut tracked {
        mapping.fetch_head = InFetchHead::No;
    }
    Ok(tracked)
}

/// The ref that `name` stands for, which may be short.
fn find<'a>(remote_refs: &'a [RemoteRef], name: &BStr) -> Option<&'a RemoteRef> {
    candidates(name)
        .iter()
        .find_map(|full| remote_refs.iter().find(|entry| entry.name == *full))
}

/// Add what `refspec` names.
fn add(
    map: &mut Vec<Mapping>,
    remote_refs: &[RemoteRef],
    refspec: &Refspec,
    refs: &Refs,
) -> Result<(), Error> {
    if refspec.negative {
        return Ok(());
    }
    let mut push = |remote: &BString, id, local: Option<BString>| {
        let local = match local {
            // A name that is no ref name, or not below `refs/`, is not stored. As git does.
            Some(name) if !name.starts_with(b"refs/") => return,
            Some(name) => match FullName::try_from(name) {
                Ok(name) => Some(name),
                Err(_) => return,
            },
            None => None,
        };
        map.push(Mapping {
            remote: remote.clone(),
            id,
            local,
            force: refspec.force,
            fetch_head: InFetchHead::NotForMerge,
        });
    };
    if refspec.pattern {
        for entry in remote_refs {
            if let Some(local) = refspec.map(entry.name.as_bstr()) {
                // `refs/remotes/<name>/HEAD` is not overwritten by a branch called `HEAD`.
                if !matches!(refs.get(local.as_bstr()), Some(Target::Symbolic(_))) {
                    push(&entry.name, entry.id, Some(local));
                }
            }
        }
        return Ok(());
    }
    let local = refspec
        .destination
        .as_ref()
        .filter(|name| !name.is_empty())
        .map(|name| full_local_name(name.as_bstr()));
    if let Some(id) = refspec.object_id {
        push(&refspec.source, id, local);
        return Ok(());
    }
    let name = source(refspec);
    let found =
        find(remote_refs, name).ok_or_else(|| missing(name, refspec.destination.as_ref()))?;
    push(&found.name, found.id, local);
    Ok(())
}

pub(crate) fn full_local_name(name: &BStr) -> BString {
    let prefix: &[u8] = if name.starts_with(b"refs/") {
        b""
    } else if ["heads/", "tags/", "remotes/"]
        .iter()
        .any(|prefix| name.starts_with(prefix.as_bytes()))
    {
        b"refs/"
    } else {
        b"refs/heads/"
    };
    [prefix, name].concat().into()
}

/// Keep the first of several entries that store the same ref as the same one. One that only updates
/// a remote-tracking ref in addition gives way to any other that stores that ref.
fn without_duplicates(map: Vec<Mapping>) -> Result<Vec<Mapping>, Error> {
    let mut seen: BTreeMap<FullName, (BString, InFetchHead)> = BTreeMap::new();
    let mut out = Vec::with_capacity(map.len());
    for mapping in map {
        if let Some(local) = &mapping.local {
            match seen.get(local) {
                Some((remote, _)) if *remote == mapping.remote => continue,
                Some((_, kept))
                    if mapping.fetch_head == InFetchHead::No && *kept != InFetchHead::No =>
                {
                    continue;
                }
                Some((remote, _)) => {
                    let [first, second, local] =
                        shown([remote.as_bstr(), mapping.remote.as_bstr(), local.as_bstr()]);
                    return Err(Error::RefMap(format!(
                        "both '{first}' and '{second}' would be stored as '{local}'"
                    )));
                }
                None => {
                    let entry = (mapping.remote.clone(), mapping.fetch_head);
                    seen.insert(local.clone(), entry);
                }
            }
        }
        out.push(mapping);
    }
    Ok(out)
}

/// Where the file system ignores case, a ref is listed below the directory that was there first
/// (`Feature/b` for `feature/b`). Use that name, unless it is one of another fetched ref, so that
/// the value that is there is found.
fn use_stored_spelling(map: &mut [Mapping], refs: &Refs) {
    let targets: HashSet<BString> = map
        .iter()
        .filter_map(|mapping| mapping.local.as_ref())
        .map(|name| name.as_bstr().to_owned())
        .collect();
    for mapping in map {
        let Some(local) = &mapping.local else {
            continue;
        };
        if refs.get(local.as_bstr()).is_some() {
            continue;
        }
        let stored = refs
            .other_directory_case(local.as_bstr())
            .find(|name| !targets.contains(*name))
            .and_then(|name| FullName::try_from(name.clone()).ok());
        if let Some(stored) = stored {
            mapping.local = Some(stored);
        }
    }
}

/// The refs to remove because the remote no longer has what they were fetched from, with their
/// values.
pub(crate) fn stale(
    settings: &Settings,
    refs: &Refs,
    map: &[Mapping],
) -> Vec<(FullName, gix::ObjectId)> {
    let fetched: HashSet<&BStr> = map.iter().map(|mapping| mapping.remote.as_bstr()).collect();
    let stored: HashSet<&BStr> = map
        .iter()
        .filter_map(|mapping| mapping.local.as_ref().map(FullName::as_bstr))
        .collect();
    let mut stale = Vec::new();
    for (name, target) in refs.iter() {
        let Target::Object(id) = target else {
            continue;
        };
        let sources: Vec<BString> = settings
            .refspecs
            .iter()
            .filter(|refspec| !refspec.negative)
            .filter_map(|refspec| refspec.source_of(name.as_bstr()))
            .collect();
        if sources.is_empty()
            || stored.contains(name.as_bstr())
            || sources.iter().any(|source| {
                fetched.contains(source.as_bstr()) || is_excluded(settings, source.as_bstr())
            })
        {
            continue;
        }
        if let Ok(name) = FullName::try_from(name.clone()) {
            stale.push((name, *id));
        }
    }
    stale
}

/// The branch that the remote's `HEAD` leads to, as a full name.
pub(crate) fn head_branch(remote_refs: &[RemoteRef]) -> Option<BString> {
    let head = remote_refs.iter().find(|entry| entry.name == "HEAD")?;
    let mut branches = remote_refs
        .iter()
        .filter(|entry| entry.name.starts_with(b"refs/heads/"));
    if let Some(target) = &head.symbolic {
        return branches
            .find(|entry| entry.name == *target)
            .map(|entry| entry.name.clone());
    }
    // Without that information, it is the only branch with the same value.
    let mut same = branches.filter(|entry| entry.id == head.id);
    let first = same.next()?;
    same.next().is_none().then(|| first.name.clone())
}

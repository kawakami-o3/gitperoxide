//! What is merged: the commit that a name leads to, and what git says about it.

use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::object::Kind as ObjectKind;
use gix::refs::{FullName, Target};

use super::Error;
use crate::lookup;
use crate::ref_update::MAX_REFS_READ;
use crate::worktrees;

/// How git's message calls it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Branch,
    Tag,
    RemoteTrackingBranch,
    Commit,
}

/// The commit to merge.
pub(super) struct Theirs {
    /// As the caller wrote it.
    pub(super) name: BString,
    pub(super) kind: Kind,
    pub(super) commit: ObjectId,
    /// The annotated tag that the ref has as its value.
    pub(super) tag: Option<Tag>,
}

pub(super) struct Tag {
    id: ObjectId,
    data: Vec<u8>,
}

/// Names that git reads in another way than as a ref below `refs/`.
const SPECIAL: [&str; 4] = ["-", "@", "HEAD", "FETCH_HEAD"];

impl Theirs {
    pub(super) fn find(repo: &gix::Repository, name: &BStr) -> Result<Theirs, Error> {
        let not_found = || Error::NotFound(name.to_owned());
        let hash = repo.object_hash();
        if name.len() == hash.len_in_hex() && name.iter().all(u8::is_ascii_hexdigit) {
            let id = ObjectId::from_hex(name).map_err(|_| not_found())?;
            let object = lookup::try_find(repo, id).map_err(Error::objects)?;
            return match object.ok_or_else(not_found)?.kind {
                ObjectKind::Commit => Ok(Theirs {
                    name: name.to_owned(),
                    kind: Kind::Commit,
                    commit: id,
                    tag: None,
                }),
                ObjectKind::Tag => Err(Error::Unsupported(
                    "the id of a tag, which is merged by the name of its ref".into(),
                )),
                _ => Err(Error::NotACommit(name.to_owned())),
            };
        }
        if SPECIAL.iter().any(|special| name == special) {
            return Err(not_found());
        }
        let candidates: Vec<BString> = if name.starts_with(b"refs/") {
            vec![name.to_owned()]
        } else {
            if is_root_ref(repo, name)? {
                return Err(not_found());
            }
            [
                ("refs/", ""),
                ("refs/tags/", ""),
                ("refs/heads/", ""),
                ("refs/remotes/", ""),
                ("refs/remotes/", "/HEAD"),
            ]
            .iter()
            .map(|(before, after)| {
                let mut full = BString::from(*before);
                full.extend_from_slice(name);
                full.extend_from_slice(after.as_bytes());
                full
            })
            .collect()
        };
        for candidate in candidates {
            let Ok(full) = FullName::try_from(candidate) else {
                return Err(not_found());
            };
            if let Some((end, value)) = value_of(repo, full)? {
                return Theirs::of_ref(repo, name, &end, value);
            }
        }
        Err(not_found())
    }

    /// `name` stands for the ref `end`, which has the value `value`.
    fn of_ref(
        repo: &gix::Repository,
        name: &BStr,
        end: &FullName,
        value: ObjectId,
    ) -> Result<Theirs, Error> {
        let object = repo.find_object(value).map_err(Error::objects)?;
        let tag = (object.kind == ObjectKind::Tag).then(|| Tag {
            id: value,
            data: object.data.clone(),
        });
        let object = object.peel_tags_to_end().map_err(Error::objects)?;
        if object.kind != ObjectKind::Commit {
            return Err(Error::NotACommit(name.to_owned()));
        }
        let end = end.as_bstr();
        let kind = if end.starts_with(b"refs/heads/") {
            Kind::Branch
        } else if end.starts_with(b"refs/tags/") || tag.is_some() && !is_remote(end) {
            Kind::Tag
        } else if is_remote(end) {
            Kind::RemoteTrackingBranch
        } else {
            Kind::Commit
        };
        Ok(Theirs {
            name: name.to_owned(),
            kind,
            commit: object.id,
            tag,
        })
    }

    /// Whether it is a tag that the repository does not have under its own name. git does not
    /// fast-forward to one by default, as nothing would keep it.
    pub(super) fn is_throwaway_tag(&self, repo: &gix::Repository) -> Result<bool, Error> {
        let Some(tag) = &self.tag else {
            return Ok(false);
        };
        let mut full = BString::from("refs/tags/");
        full.extend_from_slice(tag.name().unwrap_or_default());
        let Ok(full) = FullName::try_from(full) else {
            return Ok(true);
        };
        Ok(value_of(repo, full)?.is_none_or(|(_, value)| value != tag.id))
    }
}

impl Tag {
    /// The name in the tag.
    fn name(&self) -> Option<&[u8]> {
        self.data
            .lines()
            .take_while(|line| !line.is_empty())
            .find_map(|line| line.strip_prefix(b"tag "))
    }

    /// Whether git takes it for signed: it then verifies the tag, and writes it into the commit.
    pub(super) fn is_signed(&self) -> bool {
        let signatures: [&[u8]; 4] = [
            b"-----BEGIN PGP SIGNATURE-----",
            b"-----BEGIN PGP MESSAGE-----",
            b"-----BEGIN SIGNED MESSAGE-----",
            b"-----BEGIN SSH SIGNATURE-----",
        ];
        self.data
            .lines()
            .any(|line| signatures.iter().any(|start| line.starts_with(start)))
    }

    /// The message of the tag.
    pub(super) fn body(&self) -> &[u8] {
        match self.data.find(b"\n\n") {
            Some(at) => &self.data[at + 2..],
            None => b"",
        }
    }
}

fn is_remote(name: &BStr) -> bool {
    name.starts_with(b"refs/remotes/")
}

/// The ref that `name` leads to through symbolic refs, and its value, if it has one.
fn value_of(
    repo: &gix::Repository,
    mut name: FullName,
) -> Result<Option<(FullName, ObjectId)>, Error> {
    for _ in 0..MAX_REFS_READ {
        let found = worktrees::find_ref(repo, name.as_ref()).map_err(|err| match err {
            worktrees::Error::Unsupported(what) => Error::Unsupported(what),
            worktrees::Error::Ref(err) => Error::Objects(err),
        })?;
        match found.map(|reference| reference.target) {
            None => return Ok(None),
            Some(Target::Object(id)) => return Ok(Some((name, id))),
            Some(Target::Symbolic(next)) => name = next,
        }
    }
    Ok(None)
}

/// Whether the git directory has a file `name` that reads as a ref, such as `ORIG_HEAD`, which
/// git takes before any ref below `refs/`.
fn is_root_ref(repo: &gix::Repository, name: &BStr) -> Result<bool, Error> {
    // A name that no ref can have may lead out of the directory.
    if gix::validate::reference::name_partial(name).is_err() {
        return Ok(false);
    }
    let mut files = vec![(repo.git_dir(), name), (repo.common_dir(), name)];
    // With these names, git reads the refs of other worktrees.
    let of_worktree = if let Some(rest) = name.strip_prefix(b"main-worktree/") {
        files.push((repo.common_dir(), rest.as_bstr()));
        Some(rest)
    } else {
        name.strip_prefix(b"worktrees/")
            .and_then(|name| name.splitn_str(2, "/").nth(1))
    };
    if of_worktree.is_some_and(|rest| rest.starts_with(b"refs/")) {
        return Ok(true);
    }
    for (dir, name) in files {
        let Ok(name) = gix::path::from_bstr(name) else {
            continue;
        };
        let path = dir.join(name);
        if !path.is_file() {
            continue;
        }
        let data = std::fs::read(&path).map_err(Error::objects)?;
        let hex = repo.object_hash().len_in_hex();
        let is_id = data.len() >= hex && data[..hex].iter().all(u8::is_ascii_hexdigit);
        if is_id || data.starts_with(b"ref:") {
            return Ok(true);
        }
    }
    Ok(false)
}

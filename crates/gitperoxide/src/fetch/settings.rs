//! The settings a fetch follows, and those it refuses.

use gix::bstr::{BStr, BString, ByteSlice};
use gix::negotiate::Algorithm;
use gix::protocol::transport::Protocol;

use crate::git_config::{boolean, last_entry};
use crate::ref_update::Refs;
use crate::remote_config::{FetchDefaults, FollowHead, Operation, Refspec, Remote, Remotes, Tags};

/// What the configuration says about fetching from one remote.
pub(crate) struct Settings {
    /// `remote.<name>.fetch`, and the refspec for all tags with `pruneTags`.
    pub(crate) refspecs: Vec<Refspec>,
    pub(crate) tags: Tags,
    pub(crate) prune: bool,
    pub(crate) follow_head: FollowHead,
    pub(crate) merge: Merge,
    pub(crate) algorithm: Algorithm,
    pub(crate) version: Protocol,
}

/// What `branch.<name>.remote` and `merge` of the current branch say.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Merge {
    /// Whether both are set, for whichever remote.
    pub(crate) configured: bool,
    /// The refs to merge, if they are those of the remote fetched from.
    pub(crate) names: Vec<BString>,
}

impl Settings {
    /// Read the settings for `remote`. `prune` is the caller's choice. The error says which
    /// setting is not supported, or makes git fail.
    pub(crate) fn read(
        repo: &gix::Repository,
        config: &gix::config::File,
        remotes: &Remotes,
        remote: &Remote,
        refs: &Refs,
        prune: Option<bool>,
    ) -> Result<Settings, String> {
        check_supported(config, remotes, remote)?;
        let defaults = FetchDefaults::from_config(config)?;
        let mut refspecs = remote.fetch.clone();
        if remote.prune_tags.or(defaults.prune_tags) == Some(true) {
            refspecs.push(all_tags(repo.object_hash()));
        }
        // git fails on the setting for all remotes only where it counts.
        let follow_head = match remote.follow_head {
            None if !refspecs.is_empty() => defaults.follow_head?,
            follow_head => follow_head,
        };
        Ok(Settings {
            refspecs,
            tags: remote.tags,
            prune: prune
                .or(remote.prune)
                .or(defaults.prune)
                .unwrap_or_default(),
            follow_head: follow_head.unwrap_or_default(),
            merge: merge(remotes, remote.name.as_bstr(), refs),
            algorithm: algorithm(config)?,
            version: version(config)?,
        })
    }

    /// Whether a refspec stores refs, with which tags follow.
    pub(crate) fn stores_refs(&self) -> bool {
        self.refspecs.iter().any(|refspec| {
            refspec
                .destination
                .as_ref()
                .is_some_and(|to| !to.is_empty())
        })
    }

    /// Whether tags that point to fetched objects are fetched too.
    pub(crate) fn follows_tags(&self) -> bool {
        self.tags == Tags::Following && self.stores_refs()
    }

    /// Whether the remote's `HEAD` is recorded as `refs/remotes/<name>/HEAD`.
    pub(crate) fn follows_head(&self) -> bool {
        self.follow_head != FollowHead::Never && !self.refspecs.is_empty()
    }
}

/// `refs/tags/*:refs/tags/*`.
pub(crate) fn all_tags(object_hash: gix::hash::Kind) -> Refspec {
    Refspec::parse(
        "refs/tags/*:refs/tags/*".into(),
        Operation::Fetch,
        object_hash,
    )
    .expect("a valid refspec")
}

fn merge(remotes: &Remotes, remote: &BStr, refs: &Refs) -> Merge {
    let head = refs.head_branch();
    let Some(branch) = head
        .as_ref()
        .and_then(|name| name.as_bstr().strip_prefix(b"refs/heads/"))
        .and_then(|short| remotes.branch(short.into()))
    else {
        return Merge::default();
    };
    match &branch.remote {
        Some(name) if !branch.merge.is_empty() => Merge {
            configured: true,
            names: if name == remote {
                branch.merge.clone()
            } else {
                Vec::new()
            },
        },
        _ => Merge::default(),
    }
}

/// `fetch.negotiationAlgorithm`, and `feature.experimental`, which changes its default.
fn algorithm(config: &gix::config::File) -> Result<Algorithm, String> {
    let default = match boolean(config, "feature", None, "experimental")? {
        Some(true) => Algorithm::Skipping,
        _ => Algorithm::Consecutive,
    };
    let Some(entry) = last_entry(config, "fetch", None, "negotiationalgorithm")? else {
        return Ok(default);
    };
    let value = entry.value.unwrap_or_default().to_ascii_lowercase();
    match value.as_slice() {
        b"skipping" => Ok(Algorithm::Skipping),
        b"noop" => Ok(Algorithm::Noop),
        b"consecutive" => Ok(Algorithm::Consecutive),
        b"default" => Ok(default),
        _ => Err("a value of fetch.negotiationAlgorithm that git does not know".into()),
    }
}

fn version(config: &gix::config::File) -> Result<Protocol, String> {
    let Some(entry) = last_entry(config, "protocol", None, "version")? else {
        return Ok(Protocol::V2);
    };
    match entry.value.unwrap_or_default().as_slice() {
        b"0" => Ok(Protocol::V0),
        b"1" => Ok(Protocol::V1),
        b"2" => Ok(Protocol::V2),
        _ => Err("a value of protocol.version that git does not know".into()),
    }
}

fn check_supported(
    config: &gix::config::File,
    remotes: &Remotes,
    remote: &Remote,
) -> Result<(), String> {
    let fsck = match boolean(config, "fetch", None, "fsckobjects")? {
        Some(on) => on,
        None => boolean(config, "transfer", None, "fsckobjects")?.unwrap_or_default(),
    };
    if fsck {
        return Err("checking received objects (fetch.fsckObjects or transfer.fsckObjects)".into());
    }
    // Objects that are left out on purpose cannot be told from missing ones.
    if config.string("extensions.partialClone").is_some() || remotes.any_partial() {
        return Err("a partial clone".into());
    }
    if remote.server_options {
        return Err("remote.<name>.serverOption".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str) -> gix::config::File {
        text.parse().expect("valid configuration")
    }

    #[test]
    fn algorithms_and_versions_are_read_as_git_reads_them() {
        let of = |text: &str| algorithm(&config(text)).map(|algorithm| algorithm.to_string());
        assert_eq!(of(""), Ok("consecutive".into()));
        assert_eq!(of("[feature]\n\texperimental"), Ok("skipping".into()));
        let both = "[feature]\n\texperimental\n[fetch]\n\tnegotiationAlgorithm = default";
        assert_eq!(of(both), Ok("skipping".into()));
        assert_eq!(
            of("[fetch]\n\tnegotiationAlgorithm = Skipping"),
            Ok("skipping".into())
        );
        assert!(of("[fetch]\n\tnegotiationAlgorithm = other").is_err());
        assert_eq!(version(&config("")), Ok(Protocol::V2));
        assert_eq!(
            version(&config("[protocol]\n\tversion = 1")),
            Ok(Protocol::V1)
        );
        assert!(version(&config("[protocol]\n\tversion = 3")).is_err());
    }

    #[test]
    fn settings_that_change_what_is_fetched_are_refused() {
        let check = |text: &str| {
            let config = config(&format!("[remote \"o\"]\n\turl = u\n{text}"));
            let remotes = Remotes::from_config(&config, gix::hash::Kind::Sha1)?;
            check_supported(&config, &remotes, remotes.find("o".into()).expect("o"))
        };
        for text in [
            "[fetch]\n\tfsckObjects",
            "[transfer]\n\tfsckObjects = true",
            "[extensions]\n\tpartialClone = o",
            "[remote \"p\"]\n\tpromisor = true",
            "[remote \"p\"]\n\tpartialCloneFilter = blob:none",
            "[remote \"o\"]\n\tserverOption = x",
        ] {
            assert!(check(text).is_err(), "{text}");
        }
        for text in [
            "",
            "[transfer]\n\tfsckObjects = true\n[fetch]\n\tfsckObjects = false",
            "[remote \"p\"]\n\tpromisor = false",
            "[remote \"p\"]\n\tserverOption = x",
            "[remote \"o\"]\n\tserverOption = x\n\tserverOption =",
        ] {
            assert_eq!(check(text), Ok(()), "{text}");
        }
    }
}

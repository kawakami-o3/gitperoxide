//! What `HEAD` of the new repository becomes.

use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::refs::FullName;

use crate::fetch::map::Mapping;
use crate::fetch::receive::Listed;

/// What to make of the remote's `HEAD`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Choice {
    Branch {
        name: FullName,
        id: ObjectId,
        /// The ref that stores the remote's branch, if `HEAD` of the remote led to this one.
        tracking: Option<FullName>,
    },
    /// This leads to a commit, but may be a tag.
    Detached(ObjectId),
    Unborn(FullName),
}

/// Decide as git does. `map` is what is fetched, and `default_branch` the name git gives the first
/// branch of a repository, or why there is none.
pub(super) fn choose(
    listed: &Listed,
    map: &[Mapping],
    default_branch: Result<&FullName, &String>,
) -> Result<Choice, String> {
    let branch = |name: &BStr| {
        map.iter()
            .find(|entry| entry.remote == name && name.starts_with(b"refs/heads/"))
    };
    let found = |entry: &Mapping, led_there: bool| -> Result<Choice, String> {
        Ok(Choice::Branch {
            name: full_name(entry.remote.as_bstr())?,
            id: entry.id,
            tracking: entry.local.clone().filter(|_| led_there),
        })
    };
    if let Some(head) = listed.refs.iter().find(|entry| entry.name == "HEAD") {
        let guess = match &head.symbolic {
            Some(target) => branch(target.as_bstr()),
            // The remote did not tell, or its `HEAD` is detached: take a branch that has the same
            // value.
            None => {
                let same = |name: &BStr| branch(name).filter(|entry| entry.id == head.id);
                let preferred = match default_branch {
                    Ok(name) => same(name.as_bstr()),
                    Err(_) => None,
                };
                preferred
                    .or_else(|| same("refs/heads/master".into()))
                    .or_else(|| {
                        map.iter().find(|entry| {
                            entry.id == head.id && entry.remote.starts_with(b"refs/heads/")
                        })
                    })
            }
        };
        return match guess {
            Some(entry) => found(entry, true),
            None => Ok(Choice::Detached(head.id)),
        };
    }
    let told = listed
        .unborn_head
        .as_ref()
        .filter(|name| name.starts_with(b"refs/heads/"))
        .and_then(|name| full_name(name.as_bstr()).ok());
    let name = match told {
        Some(name) => name,
        None => default_branch.map_err(String::clone)?.clone(),
    };
    match branch(name.as_bstr()) {
        Some(entry) => found(entry, false),
        None => Ok(Choice::Unborn(name)),
    }
}

/// The name of the first branch of a repository: `init.defaultBranch`, or `master`.
pub(super) fn default_branch(config: &gix::config::File) -> Result<FullName, String> {
    let short = match crate::git_config::last_entry(config, "init", None, "defaultbranch")? {
        Some(entry) => entry
            .value
            .ok_or("init.defaultBranch without a value, on which git fails")?,
        None => "master".into(),
    };
    full_name([b"refs/heads/", short.as_bytes()].concat().as_bstr())
        .map_err(|_| "an init.defaultBranch that is no branch name".into())
}

fn full_name(name: &BStr) -> Result<FullName, String> {
    FullName::try_from(BString::from(name)).map_err(|_| format!("a branch called '{name}'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::map::{InFetchHead, RemoteRef};

    fn id(digit: char) -> ObjectId {
        ObjectId::from_hex(digit.to_string().repeat(40).as_bytes()).expect("hexadecimal")
    }

    fn name(name: &str) -> FullName {
        FullName::try_from(name).expect("a valid name")
    }

    /// Choose from `refs` (name, value), with `HEAD` pointing to `symbolic`.
    fn choice(refs: &[(&str, char)], symbolic: Option<&str>, unborn: Option<&str>) -> Choice {
        let refs: Vec<RemoteRef> = refs
            .iter()
            .map(|(name, value)| RemoteRef {
                name: (*name).into(),
                id: id(*value),
                peeled: None,
                symbolic: symbolic.filter(|_| *name == "HEAD").map(Into::into),
            })
            .collect();
        let map: Vec<Mapping> = refs
            .iter()
            .map(|entry| Mapping {
                remote: entry.name.clone(),
                id: entry.id,
                local: entry
                    .name
                    .strip_prefix(b"refs/heads/")
                    .map(|short| name(&format!("refs/remotes/o/{}", short.as_bstr()))),
                force: true,
                fetch_head: InFetchHead::NotForMerge,
            })
            .collect();
        let listed = Listed {
            refs,
            unborn_head: unborn.map(Into::into),
        };
        choose(&listed, &map, Ok(&name("refs/heads/first"))).expect("a choice")
    }

    fn branch(short: &str, value: char, tracked: bool) -> Choice {
        Choice::Branch {
            name: name(&format!("refs/heads/{short}")),
            id: id(value),
            tracking: tracked.then(|| name(&format!("refs/remotes/o/{short}"))),
        }
    }

    #[test]
    fn head_follows_the_remote() {
        let refs = [("HEAD", '1'), ("refs/heads/a", '1'), ("refs/heads/b", '1')];
        let b = choice(&refs, Some("refs/heads/b"), None);
        assert_eq!(b, branch("b", '1', true));
        for target in ["refs/heads/gone", "refs/tags/t"] {
            assert_eq!(choice(&refs, Some(target), None), Choice::Detached(id('1')));
        }
    }

    #[test]
    fn a_branch_with_the_same_value_stands_for_head() {
        let mut refs = vec![
            ("HEAD", '1'),
            ("refs/heads/a", '2'),
            ("refs/heads/b", '1'),
            ("refs/heads/c", '1'),
        ];
        assert_eq!(choice(&refs, None, None), branch("b", '1', true));
        refs.push(("refs/heads/master", '1'));
        assert_eq!(choice(&refs, None, None), branch("master", '1', true));
        refs.push(("refs/heads/first", '1'));
        assert_eq!(choice(&refs, None, None), branch("first", '1', true));
        assert_eq!(
            choice(&refs[..2], None, None),
            Choice::Detached(id('1')),
            "no branch has the value"
        );
    }

    #[test]
    fn without_a_value_head_is_unborn() {
        let unborn = |short: &str| Choice::Unborn(name(&format!("refs/heads/{short}")));
        assert_eq!(choice(&[], None, Some("refs/heads/x")), unborn("x"));
        assert_eq!(choice(&[], None, None), unborn("first"));
        for target in ["refs/tags/x", "refs/heads/a..b"] {
            assert_eq!(choice(&[], None, Some(target)), unborn("first"));
        }
        let refs = [("refs/heads/first", '1')];
        assert_eq!(choice(&refs, None, None), branch("first", '1', false));
    }

    #[test]
    fn the_default_branch_is_configured() {
        let of = |text: &str| default_branch(&text.parse().expect("valid configuration"));
        assert_eq!(of(""), Ok(name("refs/heads/master")));
        assert_eq!(
            of("[init]\n\tdefaultBranch = x/y"),
            Ok(name("refs/heads/x/y"))
        );
        assert!(of("[init]\n\tdefaultBranch").is_err());
        assert!(of("[init]\n\tdefaultBranch = a..b").is_err());
    }
}

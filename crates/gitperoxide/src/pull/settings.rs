//! The settings that `git pull --ff-only` and the `git merge` it starts read, and what is refused
//! of them before anything is fetched.

use gix::bstr::{BStr, ByteSlice};

use super::Error;
use crate::checkout::Mode;
use crate::git_config::{git_bool, last_entry};
use crate::merge::settings::{self, Key, Kind, unreadable};

/// What `git_pull_config` reads, every occurrence of it, before git fetches. Keys in lower case.
const PULL_KEYS: [Key; 3] = [
    ("rebase", "autostash", Kind::Bool),
    ("pull", "autostash", Kind::Bool),
    ("submodule", "recurse", Kind::Bool),
];

/// The strategies that git has built in. git looks for another as the program
/// `git-merge-<name>`, and fails if there is none.
const STRATEGIES: [&str; 6] = ["ort", "recursive", "resolve", "octopus", "ours", "subtree"];

/// Refuse what is refused of the settings before anything is fetched. `branch` is the short name
/// of the branch `HEAD` refers to, `born` whether `HEAD` has a value.
pub(super) fn check(
    config: &gix::config::File,
    mode: Mode,
    branch: Option<&BStr>,
    born: bool,
) -> Result<(), Error> {
    if mode == Mode::Force {
        // `git fetch` reads it before anything else, and `git reset` again.
        return settings::check_keys(config, &PULL_KEYS[2..]).map_err(Error::Unsupported);
    }
    settings::check_keys(config, &PULL_KEYS).map_err(Error::Unsupported)?;
    check_rebase(config, branch)?;
    // `git pull` checks out the first commit of an unborn branch itself, without `git merge`.
    if !born {
        return Ok(());
    }
    settings::check(config, branch, &STRATEGIES).map_err(Error::Unsupported)
}

/// `branch.<name>.rebase`, or else `pull.rebase`: only the last value is read, as git reads it.
fn check_rebase(config: &gix::config::File, branch: Option<&BStr>) -> Result<(), Error> {
    let last = |name, subsection, key| {
        last_entry(config, name, subsection, key).map_err(Error::Unsupported)
    };
    let (entry, key) = match branch {
        Some(branch) => match last("branch", Some(branch), "rebase")? {
            Some(entry) => (Some(entry), format!("branch.{branch}.rebase")),
            None => (last("pull", None, "rebase")?, "pull.rebase".into()),
        },
        None => (last("pull", None, "rebase")?, "pull.rebase".into()),
    };
    let Some(entry) = entry else {
        return Ok(());
    };
    let value = entry.value.as_ref().map(|value| value.as_bstr());
    let words = ["merges", "m", "interactive", "i"];
    if git_bool(value).is_some()
        || value.is_some_and(|value| words.iter().any(|word| value == word))
    {
        Ok(())
    } else {
        Err(Error::Unsupported(unreadable(&key)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_config(text: &str, mode: Mode, born: bool) -> Result<(), String> {
        let config: gix::config::File = text.parse().expect("valid configuration");
        check(&config, mode, Some("main".into()), born).map_err(|err| err.to_string())
    }

    #[test]
    fn readable_values_pass() {
        let text = "[pull]\n\trebase = merges\n\tautostash = yes\n\ttwohead = ours ort\n\
                    [merge]\n\tlog = 20\n\tverifySignatures = false\n\
                    [diff]\n\trenames = Copies\n\talgorithm = Histogram\n\tcontext = 3\n\
                    [commit]\n\tcleanup = strip\n\
                    [branch \"main\"]\n\tmergeOptions =\n\
                    [diff \"tex\"]\n\tbinary = Auto\n\twsErrorHighlight = old,\n\
                    [diff]\n\twsErrorHighlight = new,old\n\tignoreSubmodules = dirty\n";
        assert_eq!(check_config(text, Mode::Safe, true), Ok(()));
    }

    #[test]
    fn values_git_fails_on_are_refused() {
        for text in [
            "[pull]\n\trebase = bogus\n",
            "[pull]\n\trebase = preserve\n",
            "[branch \"main\"]\n\trebase = 2x\n",
            "[pull]\n\tautostash = bogus\n",
            "[rebase]\n\tautostash = bogus\n",
            "[submodule]\n\trecurse = bogus\n",
        ] {
            assert!(check_config(text, Mode::Safe, false).is_err(), "{text}");
        }
        for text in [
            "[merge]\n\tautostash = bogus\n",
            "[merge]\n\tlog = -1\n",
            "[merge]\n\tverifySignatures = true\n",
            "[commit]\n\tcleanup = bogus\n",
            "[commit]\n\tcleanup\n",
            "[pull]\n\ttwohead = custom\n",
            "[diff]\n\tcontext = -1\n",
            "[diff]\n\talgorithm = bogus\n",
            "[diff]\n\trenames = bogus\n",
            "[branch \"main\"]\n\tmergeOptions = --squash\n",
            "[pull]\n\ttwohead = ort custom\n",
            "[diff]\n\trenameLimit = bogus\n",
            "[diff]\n\tsuppress-blank-empty = bogus\n",
            "[diff]\n\tignoreSubmodules = bogus\n",
            "[diff]\n\twsErrorHighlight = new,,old\n",
            "[diff]\n\tdirstat\n",
            "[diff \"tex\"]\n\tbinary = bogus\n",
            "[diff \"tex\"]\n\tfuncname\n",
        ] {
            assert!(check_config(text, Mode::Safe, true).is_err(), "{text}");
            assert_eq!(check_config(text, Mode::Safe, false), Ok(()), "{text}");
            assert_eq!(check_config(text, Mode::Force, true), Ok(()), "{text}");
        }
    }

    #[test]
    fn earlier_values_count_where_git_reads_each() {
        let text = "[merge]\n\tautostash = bogus\n\tautostash = true\n";
        assert!(check_config(text, Mode::Safe, true).is_err());
        // Only the last value of `pull.rebase` is read.
        let text = "[pull]\n\trebase = bogus\n\trebase = true\n";
        assert_eq!(check_config(text, Mode::Safe, true), Ok(()));
    }

    #[test]
    fn force_reads_only_submodule_recurse() {
        assert!(check_config("[submodule]\n\trecurse = bogus\n", Mode::Force, true).is_err());
        assert_eq!(
            check_config("[pull]\n\trebase = bogus\n", Mode::Force, true),
            Ok(())
        );
    }
}

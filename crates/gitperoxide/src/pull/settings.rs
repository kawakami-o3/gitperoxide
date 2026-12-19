//! The settings that `git pull --ff-only` and the `git merge` it starts read, and what is refused
//! of them before anything is fetched.

use gix::bstr::{BStr, ByteSlice};

use super::Error;
use crate::checkout::Mode;
use crate::git_config::{Entry, entries, git_bool};

/// How git reads a value, and fails on one it cannot read.
#[derive(Clone, Copy)]
enum Kind {
    /// `git_config_bool`.
    Bool,
    /// `git_config_bool_or_int`, where a negative number is refused (`merge.log`).
    BoolOrCount,
    /// `git_config_int`.
    Int,
    /// `git_config_int`, where a negative number is refused.
    Count,
    /// A string, which a key without a value lacks (`git_config_string`).
    Text,
    /// `git_config_rename`: a boolean, `copy` or `copies`.
    Rename,
    /// `diff.algorithm`.
    Algorithm,
    /// A boolean or `auto` (`binary` of a diff driver).
    BoolOrAuto,
    /// `diff.ignoreSubmodules`: `all`, `untracked`, `dirty` or `none`.
    IgnoreSubmodules,
    /// `diff.wsErrorHighlight`: a list of `none`, `default`, `all`, `new`, `old` and `context`,
    /// separated by commas.
    WsErrorHighlight,
}

/// What `git_pull_config` reads, every occurrence of it, before git fetches. Keys in lower case.
const PULL_KEYS: [(&str, Option<&str>, &str, Kind); 3] = [
    ("rebase", None, "autostash", Kind::Bool),
    ("pull", None, "autostash", Kind::Bool),
    ("submodule", None, "recurse", Kind::Bool),
];

/// What `git_merge_config` reads (with `fmt_merge_msg_config`, `git_diff_ui_config` and
/// `git_diff_basic_config`), every occurrence of it, when `git pull` starts `git merge`.
///
/// Color settings (`color.*`, `diff.color`, `diff.color.<slot>`, `diff.colorMoved`,
/// `diff.colorMovedWS`) and what `git_default_config` reads are not checked: git's merge reads
/// them for its output and as every command does, not for what a fast-forward writes.
const MERGE_KEYS: [(&str, Option<&str>, &str, Kind); 35] = [
    ("merge", None, "verifysignatures", Kind::Bool),
    ("merge", None, "defaulttoupstream", Kind::Bool),
    ("merge", None, "autostash", Kind::Bool),
    ("merge", None, "branchdesc", Kind::Bool),
    ("merge", None, "log", Kind::BoolOrCount),
    ("merge", None, "summary", Kind::BoolOrCount),
    ("merge", None, "suppressdest", Kind::Text),
    ("commit", None, "gpgsign", Kind::Bool),
    ("commit", None, "cleanup", Kind::Text),
    ("pull", None, "twohead", Kind::Text),
    ("pull", None, "octopus", Kind::Text),
    ("diff", None, "context", Kind::Count),
    ("diff", None, "interhunkcontext", Kind::Count),
    ("diff", None, "renames", Kind::Rename),
    ("diff", None, "autorefreshindex", Kind::Bool),
    ("diff", None, "mnemonicprefix", Kind::Bool),
    ("diff", None, "noprefix", Kind::Bool),
    ("diff", None, "srcprefix", Kind::Text),
    ("diff", None, "dstprefix", Kind::Text),
    ("diff", None, "relative", Kind::Bool),
    ("diff", None, "statnamewidth", Kind::Int),
    ("diff", None, "statgraphwidth", Kind::Int),
    ("diff", None, "external", Kind::Text),
    ("diff", None, "trustexitcode", Kind::Bool),
    ("diff", None, "wordregex", Kind::Text),
    ("diff", None, "orderfile", Kind::Text),
    ("diff", None, "ignoresubmodules", Kind::IgnoreSubmodules),
    ("diff", None, "submodule", Kind::Text),
    ("diff", None, "algorithm", Kind::Algorithm),
    ("diff", None, "renamelimit", Kind::Int),
    ("diff", None, "wserrorhighlight", Kind::WsErrorHighlight),
    ("diff", None, "suppressblankempty", Kind::Bool),
    ("diff", None, "suppress-blank-empty", Kind::Bool),
    ("diff", None, "dirstat", Kind::Text),
    ("diff", None, "indentheuristic", Kind::Bool),
];

/// What `userdiff_config` reads of every `diff.<driver>.*`, whatever the name of the driver.
const DRIVER_KEYS: [(&str, Kind); 9] = [
    ("funcname", Kind::Text),
    ("xfuncname", Kind::Text),
    ("binary", Kind::BoolOrAuto),
    ("command", Kind::Text),
    ("trustexitcode", Kind::Bool),
    ("textconv", Kind::Text),
    ("cachetextconv", Kind::Bool),
    ("wordregex", Kind::Text),
    ("algorithm", Kind::Text),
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
        return check_keys(config, &PULL_KEYS[2..]);
    }
    check_keys(config, &PULL_KEYS)?;
    check_rebase(config, branch)?;
    // `git pull` checks out the first commit of an unborn branch itself, without `git merge`.
    if !born {
        return Ok(());
    }
    check_keys(config, &MERGE_KEYS)?;
    check_drivers(config)?;
    // git reads the last value, and splits it into options as a shell would. With a detached
    // `HEAD`, git's merge takes `HEAD` for the name of the branch.
    let branch = branch.unwrap_or("HEAD".into());
    if let Some(entry) = last(config, "branch", Some(branch), "mergeoptions")?
        && entry
            .value
            .as_ref()
            .is_none_or(|value| !value.trim().is_empty())
    {
        return Err(Error::Unsupported(format!(
            "branch.{branch}.mergeOptions, whose options change what git's merge does"
        )));
    }
    if last(config, "merge", None, "verifysignatures")?.is_some_and(|entry| {
        git_bool(entry.value.as_ref().map(|value| value.as_bstr())) == Some(true)
    }) {
        return Err(Error::Unsupported(
            "merge.verifySignatures, which needs gpg to check the commits".into(),
        ));
    }
    if let Some(entry) = last(config, "commit", None, "cleanup")?
        && let Some(value) = &entry.value
        && !["default", "verbatim", "whitespace", "strip", "scissors"]
            .iter()
            .any(|name| value == name)
    {
        return Err(unreadable("commit.cleanup"));
    }
    // git splits the value at each space, and looks for every name it does not know as a program.
    if let Some(entry) = last(config, "pull", None, "twohead")?
        && let Some(value) = &entry.value
        && value
            .split(|byte| *byte == b' ')
            .any(|name| !STRATEGIES.iter().any(|known| name == known.as_bytes()))
    {
        return Err(Error::Unsupported(
            "a merge strategy in pull.twohead that git does not have built in, for which git \
             looks for a program"
                .into(),
        ));
    }
    Ok(())
}

/// `branch.<name>.rebase`, or else `pull.rebase`: only the last value is read, as git reads it.
fn check_rebase(config: &gix::config::File, branch: Option<&BStr>) -> Result<(), Error> {
    let (entry, key) = match branch {
        Some(branch) => match last(config, "branch", Some(branch), "rebase")? {
            Some(entry) => (Some(entry), format!("branch.{branch}.rebase")),
            None => (last(config, "pull", None, "rebase")?, "pull.rebase".into()),
        },
        None => (last(config, "pull", None, "rebase")?, "pull.rebase".into()),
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
        Err(unreadable(&key))
    }
}

fn check_keys(
    config: &gix::config::File,
    keys: &[(&str, Option<&str>, &str, Kind)],
) -> Result<(), Error> {
    for (name, subsection, key, kind) in keys {
        let subsection = subsection.map(|subsection| subsection.as_bytes().as_bstr());
        for entry in all(config, name, subsection, key)? {
            let value = entry.value.as_ref().map(|value| value.as_bstr());
            if !readable(*kind, value) {
                return Err(unreadable(&format!("{name}.{key}")));
            }
        }
    }
    Ok(())
}

/// Check [`DRIVER_KEYS`] in every `diff` section with a subsection.
fn check_drivers(config: &gix::config::File) -> Result<(), Error> {
    for section in config.sections_by_name("diff").into_iter().flatten() {
        if section.header().subsection_name().is_none() {
            continue;
        }
        for entry in entries(&section).map_err(Error::Unsupported)? {
            let Some((_, kind)) = DRIVER_KEYS.iter().find(|(key, _)| entry.key == *key) else {
                continue;
            };
            let value = entry.value.as_ref().map(|value| value.as_bstr());
            if !readable(*kind, value) {
                return Err(unreadable(&format!("diff.<driver>.{}", entry.key)));
            }
        }
    }
    Ok(())
}

fn readable(kind: Kind, value: Option<&BStr>) -> bool {
    match kind {
        Kind::Bool => git_bool(value).is_some(),
        Kind::BoolOrCount => match value.and_then(int) {
            Some(number) => number >= 0,
            None => git_bool(value).is_some(),
        },
        Kind::Int => value.and_then(int).is_some(),
        Kind::Count => value.and_then(int).is_some_and(|number| number >= 0),
        Kind::Text => value.is_some(),
        Kind::Rename => {
            git_bool(value).is_some()
                || value.is_some_and(|value| {
                    value.eq_ignore_ascii_case(b"copy") || value.eq_ignore_ascii_case(b"copies")
                })
        }
        Kind::Algorithm => value.is_some_and(|value| {
            ["myers", "default", "minimal", "patience", "histogram"]
                .iter()
                .any(|name| value.eq_ignore_ascii_case(name.as_bytes()))
        }),
        Kind::BoolOrAuto => {
            git_bool(value).is_some()
                || value.is_some_and(|value| value.eq_ignore_ascii_case(b"auto"))
        }
        Kind::IgnoreSubmodules => value.is_some_and(|value| {
            ["all", "untracked", "dirty", "none"]
                .iter()
                .any(|name| value == name)
        }),
        Kind::WsErrorHighlight => value.is_some_and(|value| {
            let words = ["none", "default", "all", "new", "old", "context"];
            let mut tokens: Vec<&[u8]> = value.split(|byte| *byte == b',').collect();
            // A comma may end the list, but no empty word may come before it.
            if tokens.len() > 1 && tokens.last().is_some_and(|last| last.is_empty()) {
                tokens.pop();
            }
            value.is_empty()
                || tokens
                    .iter()
                    .all(|token| words.iter().any(|word| *token == word.as_bytes()))
        }),
    }
}

/// The number git reads from `value` (with an optional `k`, `m` or `g`), if it fits in an `int`.
fn int(value: &BStr) -> Option<i64> {
    let number = gix::config::Integer::try_from(value).ok()?.to_decimal()?;
    i32::try_from(number).ok().map(i64::from)
}

fn unreadable(key: &str) -> Error {
    Error::Unsupported(format!("a value of {key} that git does not read"))
}

/// Every entry of `key` (in lower case) in the sections `name` with `subsection`, in order.
fn all<'a>(
    config: &'a gix::config::File,
    name: &str,
    subsection: Option<&BStr>,
    key: &'a str,
) -> Result<impl Iterator<Item = Entry> + 'a, Error> {
    let mut found = Vec::new();
    for section in config.sections_by_name(name).into_iter().flatten() {
        if section.header().subsection_name() != subsection || !section.contains_value_name(key) {
            continue;
        }
        found.extend(
            entries(&section)
                .map_err(Error::Unsupported)?
                .into_iter()
                .filter(|entry| entry.key == key),
        );
    }
    Ok(found.into_iter())
}

fn last(
    config: &gix::config::File,
    name: &str,
    subsection: Option<&BStr>,
    key: &str,
) -> Result<Option<Entry>, Error> {
    Ok(all(config, name, subsection, key)?.last())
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

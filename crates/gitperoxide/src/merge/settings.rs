//! The settings that `git merge` reads, and what is refused of them.

use gix::bstr::{BStr, ByteSlice};

use crate::git_config::{entries, git_bool, git_signed, last_entry};

/// How git reads a value, and fails on one it cannot read.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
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

/// A section, a key in it, both in lower case, and how its value is read.
pub(crate) type Key = (&'static str, &'static str, Kind);

/// What `git_merge_config` reads (with `fmt_merge_msg_config`, `git_diff_ui_config` and
/// `git_diff_basic_config`), every occurrence of it, as `git merge` starts.
///
/// Color settings (`color.*`, `diff.color`, `diff.color.<slot>`, `diff.colorMoved`,
/// `diff.colorMovedWS`) and what `git_default_config` reads are not checked: git's merge reads
/// them for its output and as every command does, not for what a fast-forward writes.
const MERGE_KEYS: [Key; 35] = [
    ("merge", "verifysignatures", Kind::Bool),
    ("merge", "defaulttoupstream", Kind::Bool),
    ("merge", "autostash", Kind::Bool),
    ("merge", "branchdesc", Kind::Bool),
    ("merge", "log", Kind::BoolOrCount),
    ("merge", "summary", Kind::BoolOrCount),
    ("merge", "suppressdest", Kind::Text),
    ("commit", "gpgsign", Kind::Bool),
    ("commit", "cleanup", Kind::Text),
    ("pull", "twohead", Kind::Text),
    ("pull", "octopus", Kind::Text),
    ("diff", "context", Kind::Count),
    ("diff", "interhunkcontext", Kind::Count),
    ("diff", "renames", Kind::Rename),
    ("diff", "autorefreshindex", Kind::Bool),
    ("diff", "mnemonicprefix", Kind::Bool),
    ("diff", "noprefix", Kind::Bool),
    ("diff", "srcprefix", Kind::Text),
    ("diff", "dstprefix", Kind::Text),
    ("diff", "relative", Kind::Bool),
    ("diff", "statnamewidth", Kind::Int),
    ("diff", "statgraphwidth", Kind::Int),
    ("diff", "external", Kind::Text),
    ("diff", "trustexitcode", Kind::Bool),
    ("diff", "wordregex", Kind::Text),
    ("diff", "orderfile", Kind::Text),
    ("diff", "ignoresubmodules", Kind::IgnoreSubmodules),
    ("diff", "submodule", Kind::Text),
    ("diff", "algorithm", Kind::Algorithm),
    ("diff", "renamelimit", Kind::Int),
    ("diff", "wserrorhighlight", Kind::WsErrorHighlight),
    ("diff", "suppressblankempty", Kind::Bool),
    ("diff", "suppress-blank-empty", Kind::Bool),
    ("diff", "dirstat", Kind::Text),
    ("diff", "indentheuristic", Kind::Bool),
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

/// Refuse what is refused of the settings that git's merge reads whatever it merges. `branch` is the
/// short name of the branch `HEAD` refers to, if it is not detached, and `strategies` are those that
/// are accepted in `pull.twohead`.
pub(crate) fn check(
    config: &gix::config::File,
    branch: Option<&BStr>,
    strategies: &[&str],
) -> Result<(), String> {
    check_keys(config, &MERGE_KEYS)?;
    check_drivers(config)?;
    // git reads the last value, and splits it into options as a shell would. With a detached
    // `HEAD`, git's merge takes `HEAD` for the name of the branch.
    let branch = branch.unwrap_or("HEAD".into());
    if let Some(entry) = last_entry(config, "branch", Some(branch), "mergeoptions")?
        && entry
            .value
            .as_ref()
            .is_none_or(|value| !value.trim().is_empty())
    {
        return Err(format!(
            "branch.{branch}.mergeOptions, whose options change what git's merge does"
        ));
    }
    if last_entry(config, "merge", None, "verifysignatures")?.is_some_and(|entry| {
        git_bool(entry.value.as_ref().map(|value| value.as_bstr())) == Some(true)
    }) {
        return Err("merge.verifySignatures, which needs gpg to check the commits".into());
    }
    if let Some(entry) = last_entry(config, "commit", None, "cleanup")?
        && let Some(value) = &entry.value
        && !["default", "verbatim", "whitespace", "strip", "scissors"]
            .iter()
            .any(|name| value == name)
    {
        return Err(unreadable("commit.cleanup"));
    }
    // git splits the value at each space, and looks for every name it does not know as a program.
    if let Some(entry) = last_entry(config, "pull", None, "twohead")?
        && let Some(value) = &entry.value
        && value
            .split(|byte| *byte == b' ')
            .any(|name| !strategies.iter().any(|known| name == known.as_bytes()))
    {
        return Err(format!(
            "a merge strategy in pull.twohead other than {}, with which git merges in another way \
             or looks for a program",
            strategies.join(", ")
        ));
    }
    Ok(())
}

/// Refuse a value of one of `keys` that git cannot read, wherever it is.
pub(crate) fn check_keys(config: &gix::config::File, keys: &[Key]) -> Result<(), String> {
    for (name, key, kind) in keys {
        for section in config.sections_by_name(name).into_iter().flatten() {
            if section.header().subsection_name().is_some() || !section.contains_value_name(key) {
                continue;
            }
            for entry in entries(&section)?.iter().filter(|entry| entry.key == *key) {
                let value = entry.value.as_ref().map(|value| value.as_bstr());
                if !readable(*kind, value) {
                    return Err(unreadable(&format!("{name}.{key}")));
                }
            }
        }
    }
    Ok(())
}

/// Check [`DRIVER_KEYS`] in every `diff` section with a subsection.
fn check_drivers(config: &gix::config::File) -> Result<(), String> {
    for section in config.sections_by_name("diff").into_iter().flatten() {
        if section.header().subsection_name().is_none() {
            continue;
        }
        for entry in entries(&section)? {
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

/// The number git reads from `value` with `git_parse_int`.
fn int(value: &BStr) -> Option<i64> {
    git_signed(Some(value), i64::from(i32::MAX))
}

pub(crate) fn unreadable(key: &str) -> String {
    format!("a value of {key} that git does not read")
}

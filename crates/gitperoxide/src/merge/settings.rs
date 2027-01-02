//! The settings that `git merge` reads, and what is refused of them.

use std::collections::HashSet;

use gix::bstr::{BStr, BString, ByteSlice};
use gix::diff::blob::Algorithm;
use gix::merge::blob::builtin_driver::text::ConflictStyle;
use gix::merge::plumbing::tree::DirectoryRenames;

use super::FastForward;
use crate::git_config::{Entry, entries, git_bool, git_signed, last_entry};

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

/// Refuse what is refused of the settings that git's merge reads whatever it merges. `branch` is
/// the short name of the branch `HEAD` refers to, if it is not detached, and `strategies` are those
/// that are accepted in `pull.twohead`.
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

/// How the message of a merge commit is cleaned up (`commit.cleanup`) without an editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cleanup {
    /// Whitespace at the ends of lines and superfluous empty lines are removed.
    Whitespace,
    Verbatim,
}

/// What git's merge reads besides where it makes a commit.
#[derive(Debug)]
pub(super) struct ForCommit {
    /// `commit.gpgSign`.
    pub(super) sign: bool,
    pub(super) cleanup: Cleanup,
    /// The patterns of `merge.suppressDest`.
    pub(super) suppress_dest: Vec<BString>,
    pub(super) algorithm: Algorithm,
    /// The limit of renamed files, if renames are looked for.
    pub(super) renames: Option<u32>,
    pub(super) directory_renames: DirectoryRenames,
    pub(super) conflict_style: ConflictStyle,
    pub(super) default_driver: Option<BString>,
    /// The names of merge drivers that have any key in the configuration.
    pub(super) drivers: HashSet<BString>,
    /// The names of diff drivers with `diff.<name>.binary`.
    pub(super) binary_diff_drivers: HashSet<BString>,
    /// The names of all diff drivers.
    pub(super) diff_drivers: HashSet<BString>,
}

/// The limit of git where none is set.
const RENAME_LIMIT: u32 = 7000;

impl ForCommit {
    /// Read them, where [`check()`] passed. The error says what is refused.
    pub(super) fn read(config: &gix::config::File) -> Result<ForCommit, String> {
        let last = |section, key| last_entry(config, section, None, key);
        let boolean = |section, key| crate::git_config::boolean(config, section, None, key);

        let cleanup = match value(&last("commit", "cleanup")?) {
            Some(mode) if mode == "strip" => {
                return Err(
                    "commit.cleanup=strip, which removes lines that start with the \
                            comment character from the message"
                        .into(),
                );
            }
            Some(mode) if mode == "verbatim" => Cleanup::Verbatim,
            _ => Cleanup::Whitespace,
        };
        if let Some(entry) = last("i18n", "commitencoding")?
            && !entry.value.as_ref().is_some_and(|name| {
                name.eq_ignore_ascii_case(b"utf-8") || name.eq_ignore_ascii_case(b"utf8")
            })
        {
            return Err("an i18n.commitEncoding other than UTF-8".into());
        }
        if log_length(config)? > 0 {
            return Err("merge.log, which lists the merged commits in the message".into());
        }
        if boolean("merge", "renormalize")? == Some(true) {
            return Err("merge.renormalize, with which git converts what it merges".into());
        }
        if let Some(entry) = last("merge", "verbosity")?
            && !readable(Kind::Int, entry.value.as_ref().map(|value| value.as_bstr()))
        {
            return Err(unreadable("merge.verbosity"));
        }
        let algorithm = match value(&last("diff", "algorithm")?) {
            None => Algorithm::Histogram,
            Some(name) => match name.to_ascii_lowercase().as_slice() {
                b"myers" | b"default" => Algorithm::Myers,
                b"minimal" => Algorithm::MyersMinimal,
                b"histogram" => Algorithm::Histogram,
                _ => {
                    return Err(format!(
                        "diff.algorithm={name}, with which gix does not merge"
                    ));
                }
            },
        };
        let renames = renames(config)?;
        let directory_renames = match last("merge", "directoryrenames")? {
            _ if renames.is_none() => DirectoryRenames::Disabled,
            None => DirectoryRenames::Conflict,
            Some(entry) => match git_bool(entry.value.as_ref().map(|value| value.as_bstr())) {
                Some(true) => DirectoryRenames::Enabled,
                Some(false) => DirectoryRenames::Disabled,
                // Also any value that git does not know.
                None => DirectoryRenames::Conflict,
            },
        };
        let mut conflict_style = ConflictStyle::Merge;
        for entry in all(config, "merge")? {
            if entry.key != "conflictstyle" {
                continue;
            }
            conflict_style = match entry.value.as_ref().map(|name| name.as_slice()) {
                Some(b"merge") => ConflictStyle::Merge,
                Some(b"diff3") => ConflictStyle::Diff3,
                Some(b"zdiff3") => ConflictStyle::ZealousDiff3,
                _ => return Err(unreadable("merge.conflictStyle")),
            };
        }
        check_keys(config, &[("merge", "default", Kind::Text)])?;
        let default_driver = last("merge", "default")?.and_then(|entry| entry.value);

        let mut drivers = HashSet::new();
        for section in config.sections_by_name("merge").into_iter().flatten() {
            let Some(name) = section.header().subsection_name() else {
                continue;
            };
            for entry in entries(&section)? {
                let is_text = matches!(entry.key.as_str(), "name" | "driver" | "recursive");
                if is_text && entry.value.is_none() {
                    return Err(unreadable(&format!("merge.<name>.{}", entry.key)));
                }
                drivers.insert(name.to_owned());
            }
        }
        let (mut diff_drivers, mut binary_diff_drivers) = (HashSet::new(), HashSet::new());
        for section in config.sections_by_name("diff").into_iter().flatten() {
            let Some(name) = section.header().subsection_name() else {
                continue;
            };
            diff_drivers.insert(name.to_owned());
            if section.contains_value_name("binary") {
                if name == "default" {
                    return Err(
                        "diff.default.binary, which git applies to files without the attribute diff"
                            .into(),
                    );
                }
                binary_diff_drivers.insert(name.to_owned());
            }
        }
        Ok(ForCommit {
            sign: boolean("commit", "gpgsign")? == Some(true),
            cleanup,
            suppress_dest: suppress_dest(config)?,
            algorithm,
            renames,
            directory_renames,
            conflict_style,
            default_driver,
            drivers,
            binary_diff_drivers,
            diff_drivers,
        })
    }
}

/// `merge.ff`. git reads each value over the one before, and passes over those it does not know.
pub(super) fn fast_forward(config: &gix::config::File) -> Result<FastForward, String> {
    let mut chosen = FastForward::Allow;
    for entry in all(config, "merge")? {
        if entry.key != "ff" {
            continue;
        }
        chosen = match git_bool(entry.value.as_ref().map(|value| value.as_bstr())) {
            Some(true) => FastForward::Allow,
            Some(false) => FastForward::Never,
            None if entry.value.is_some_and(|value| value == "only") => FastForward::Only,
            None => chosen,
        };
    }
    Ok(chosen)
}

/// The entries of the sections `name` without a subsection, in order.
fn all(config: &gix::config::File, name: &str) -> Result<Vec<Entry>, String> {
    let mut found = Vec::new();
    for section in config.sections_by_name(name).into_iter().flatten() {
        if section.header().subsection_name().is_none() {
            found.extend(entries(&section)?);
        }
    }
    Ok(found)
}

fn value(entry: &Option<Entry>) -> Option<&BStr> {
    entry.as_ref()?.value.as_ref().map(|value| value.as_bstr())
}

/// `merge.log` or its older name `merge.summary`, whichever comes last.
fn log_length(config: &gix::config::File) -> Result<i64, String> {
    let last = all(config, "merge")?
        .into_iter()
        .rfind(|entry| matches!(entry.key.as_str(), "log" | "summary"));
    Ok(match value(&last) {
        None => i64::from(last.is_some()),
        Some(value) => int(value).unwrap_or_else(|| i64::from(git_bool(Some(value)) == Some(true))),
    })
}

/// The patterns of `merge.suppressDest`. An empty value removes those before it. Without any
/// value, they are those of git.
fn suppress_dest(config: &gix::config::File) -> Result<Vec<BString>, String> {
    let mut patterns: Option<Vec<BString>> = None;
    for entry in all(config, "merge")? {
        if entry.key != "suppressdest" {
            continue;
        }
        let patterns = patterns.get_or_insert_default();
        match entry.value.filter(|value| !value.is_empty()) {
            Some(pattern) => patterns.push(pattern),
            None => patterns.clear(),
        }
    }
    Ok(patterns.unwrap_or_else(|| vec!["main".into(), "master".into()]))
}

/// The limit of renamed files, if renames are looked for.
fn renames(config: &gix::config::File) -> Result<Option<u32>, String> {
    // git reads both, and fails on either.
    let (mut enabled, mut limit) = (true, None);
    for section in ["diff", "merge"] {
        if let Some(entry) = last_entry(config, section, None, "renames")? {
            let value = entry.value.as_ref().map(|value| value.as_bstr());
            if !readable(Kind::Rename, value) {
                return Err(unreadable(&format!("{section}.renames")));
            }
            enabled = git_bool(value).unwrap_or(true);
        }
        if let Some(entry) = last_entry(config, section, None, "renamelimit")? {
            let value = entry.value.as_ref().and_then(|value| int(value.as_bstr()));
            limit = Some(value.ok_or_else(|| unreadable(&format!("{section}.renameLimit")))?);
        }
    }
    let limit = match limit {
        Some(limit) if limit < -1 => {
            return Err(
                "a merge.renameLimit or diff.renameLimit below -1, on which git's merge \
                        fails"
                    .into(),
            );
        }
        Some(limit) if limit > 0 => u32::try_from(limit).unwrap_or(RENAME_LIMIT),
        _ => RENAME_LIMIT,
    };
    Ok(enabled.then_some(limit))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<ForCommit, String> {
        ForCommit::read(&gix::config::File::try_from(text).expect("valid configuration"))
    }

    #[test]
    fn the_defaults_are_those_of_git() {
        let settings = read("").expect("settings");
        assert!(!settings.sign);
        assert_eq!(settings.cleanup, Cleanup::Whitespace);
        assert_eq!(settings.suppress_dest, ["main", "master"]);
        assert_eq!(settings.algorithm, Algorithm::Histogram);
        assert_eq!(settings.renames, Some(7000));
        assert_eq!(settings.directory_renames, DirectoryRenames::Conflict);
        assert_eq!(settings.conflict_style, ConflictStyle::Merge);
        assert!(settings.drivers.is_empty());
    }

    #[test]
    fn renames_and_their_limit_are_read_as_git_does() {
        for (text, expected) in [
            ("[merge]\nrenameLimit = 0", Some(Some(7000))),
            ("[merge]\nrenameLimit = -1", Some(Some(7000))),
            ("[merge]\nrenameLimit = -2", None),
            ("[merge]\nrenameLimit = 2k", Some(Some(2048))),
            ("[merge]\nrenameLimit", None),
            ("[diff]\nrenameLimit = 5", Some(Some(5))),
            (
                "[merge]\nrenameLimit = 6\n[diff]\nrenameLimit = 5",
                Some(Some(6)),
            ),
            ("[merge]\nrenameLimit = 6\n[diff]\nrenameLimit = x", None),
            ("[merge]\nrenames = copies", Some(Some(7000))),
            ("[merge]\nrenames = no", Some(None)),
            ("[merge]\nrenames =", Some(None)),
            ("[diff]\nrenames = no", Some(None)),
            ("[diff]\nrenames = no\n[merge]\nrenames", Some(Some(7000))),
            ("[merge]\nrenames = x", None),
        ] {
            let found = read(text).ok().map(|settings| settings.renames);
            assert_eq!(found, expected, "{text}");
        }
    }

    #[test]
    fn suppressed_branches_add_up_until_an_empty_value() {
        for (text, expected) in [
            ("suppressDest = a\nsuppressDest = b", &["a", "b"][..]),
            ("suppressDest = a\nsuppressDest =\nsuppressDest = b", &["b"]),
            ("suppressDest =", &[]),
        ] {
            let settings = read(&format!("[merge]\n{text}")).expect("settings");
            assert_eq!(settings.suppress_dest, expected, "{text}");
        }
    }

    #[test]
    fn values_that_git_does_not_know_keep_the_one_before() {
        for (text, expected) in [
            ("", FastForward::Allow),
            ("ff = only\nff = other", FastForward::Only),
            ("ff = only\nff", FastForward::Allow),
            ("ff = only\nff =", FastForward::Never),
            ("ff = Only", FastForward::Allow),
        ] {
            let text = format!("[merge]\n{text}");
            let config = gix::config::File::try_from(text.as_str()).expect("valid configuration");
            assert_eq!(fast_forward(&config), Ok(expected), "{text}");
        }
    }

    #[test]
    fn any_key_makes_a_merge_driver() {
        let text = "[merge \"a\"]\nother = x\n[merge \"b\"]\n\
                    [diff \"c\"]\nbinary\n[diff \"d\"]\ntextconv = x";
        let settings = read(text).expect("settings");
        assert_eq!(settings.drivers, HashSet::from(["a".into()]));
        assert_eq!(settings.binary_diff_drivers, HashSet::from(["c".into()]));
        assert!(read("[merge \"a\"]\ndriver").is_err());
        assert!(read("[merge]\ndefault").is_err());
    }
}

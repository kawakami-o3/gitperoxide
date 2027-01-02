//! Conversions of file content between the index and the worktree: end-of-line conversion and
//! `ident`, done by gix's filter pipeline without filter drivers, and the checks that keep them
//! the same as git's.
//!
//! git 2.98 and gix 0.92 convert the same way for `text`, `eol`, `crlf`, `core.autocrlf`,
//! `core.eol` and `ident`, except for the cases these checks refuse: filter drivers, which are
//! never run, `working-tree-encoding`, an `ident` blob that has `$Id:` in it, and settings and
//! attribute files that git reads in another way than gix.

use std::collections::HashSet;
use std::path::Path;

use gix::bstr::{BStr, BString, ByteSlice};
use gix::index::entry::Mode as EntryMode;
use gix::worktree::stack::state::attributes::Source;

use super::Error;
use super::engine::worktree_path;
use crate::git_config::boolean;

/// git ignores attribute files and blobs of this size or more (`attr.c`, `MAX_ATTR_FILE_SIZE`).
const MAX_ATTRIBUTE_FILE_SIZE: u64 = 100 * 1024 * 1024;

/// git ignores lines of attribute files of this length or more (`attr.c`, `ATTR_MAX_LINE_LENGTH`).
const MAX_ATTRIBUTE_LINE_LENGTH: usize = 2048;

/// The attributes that do not change what a checkout writes, which every system attribute file may
/// assign. Names starting with `linguist-` are accepted too.
const UNCONVERTING_ATTRIBUTES: &[&str] = &[
    "diff",
    "merge",
    "whitespace",
    "conflict-marker-size",
    "delta",
    "export-ignore",
    "export-subst",
];

/// The byte order marks other than that of UTF-8 that gix removes from attribute files.
const OTHER_BYTE_ORDER_MARKS: &[&[u8]] = &[
    b"\xfe\xff",
    b"\xff\xfe",
    b"\x00\x00\xfe\xff",
    b"\x84\x31\x95\x33",
    b"\x0e\xfe\xff",
    b"\x2b\x2f\x76",
    b"\xdd\x73\x66\x73",
    b"\xf7\x64\x4c",
    b"\xfb\xee\x28",
];

/// Refuse a repository that gix does not fully trust, such as one owned by another user that
/// `safe.directory` does not list. git refuses to work in it, and gix reads only part of its
/// configuration, leaving out settings such as `filter.<driver>.*`, `core.attributesFile` and
/// `core.safecrlf`. The trust is the one gix gave the repository when it was opened, so a
/// repository opened with full trust is accepted whatever its owner.
pub(crate) fn check_trust(repo: &gix::Repository) -> Result<(), Error> {
    if repo.git_dir_trust() != gix::sec::Trust::Full {
        return Err(Error::Unsupported(
            "a repository that gix does not fully trust, such as one owned by another user that \
             safe.directory does not list, where git refuses to work"
                .into(),
        ));
    }
    Ok(())
}

/// Refuse values of `core.autocrlf` and `core.safecrlf` on which git fails, such as `bogus`, in
/// every section of the configuration, whatever its trust. gix goes on with another value.
pub(crate) fn check_conversion_settings(config: &gix::config::Snapshot<'_>) -> Result<(), Error> {
    use gix::config::tree::Core;

    let sections = config
        .plumbing()
        .sections_by_name("core")
        .into_iter()
        .flatten()
        .filter(|section| section.header().subsection_name().is_none());
    for section in sections {
        for entry in crate::git_config::entries(&section).map_err(Error::Unsupported)? {
            // Without a value, both are true.
            let Some(value) = entry.value else {
                continue;
            };
            let (word, readable) = match &*entry.key {
                "autocrlf" => (
                    "input",
                    Core::AUTO_CRLF.try_into_autocrlf(value.as_bstr()).is_ok(),
                ),
                "safecrlf" => (
                    "warn",
                    Core::SAFE_CRLF.try_into_safecrlf(value.as_bstr()).is_ok(),
                ),
                _ => continue,
            };
            // git reads a number into fewer bits than gix.
            let readable = readable
                && (value.eq_ignore_ascii_case(word.as_bytes())
                    || crate::git_config::git_bool(Some(value.as_bstr())).is_some());
            if !readable {
                return Err(Error::Unsupported(format!(
                    "core.{}={value}, on which git fails",
                    entry.key
                )));
            }
        }
    }
    Ok(())
}

/// Refuse `GIT_ATTR_SOURCE` in the environment, whose value is `variable`: with it, git reads the
/// attributes from a tree instead of the index and the worktree, which gix does not.
pub(crate) fn check_attribute_source_variable(
    variable: Option<&std::ffi::OsStr>,
) -> Result<(), Error> {
    match variable {
        Some(_) => Err(Error::Unsupported(
            "GIT_ATTR_SOURCE in the environment, with which git reads attributes from a tree, and \
             gix does not"
                .into(),
        )),
        None => Ok(()),
    }
}

/// Refuse `attr.tree` in any section of the configuration, whatever its trust: with it, git
/// reads the attributes from that tree instead of the index and the worktree, which gix does not.
pub(crate) fn check_attribute_tree(config: &gix::config::Snapshot<'_>) -> Result<(), Error> {
    let set = config
        .plumbing()
        .sections_by_name("attr")
        .into_iter()
        .flatten()
        .filter(|section| section.header().subsection_name().is_none())
        .any(|section| section.body().contains_value_name("tree"));
    if set {
        return Err(Error::Unsupported(
            "attr.tree, with which git reads attributes from a tree, and gix does not".into(),
        ));
    }
    Ok(())
}

/// The names of the filter drivers that the configuration defines: those with a
/// `filter.<name>.*` section, in any part of the configuration, whatever its trust.
pub(crate) fn defined_drivers(config: &gix::config::Snapshot<'_>) -> HashSet<BString> {
    config
        .plumbing()
        .sections_by_name("filter")
        .into_iter()
        .flatten()
        .filter_map(|section| section.header().subsection_name().map(ToOwned::to_owned))
        .collect()
}

/// Why git may read an attribute file or blob of `size` bytes in another way than gix, if it may.
pub(crate) fn size_problem(size: u64) -> Option<&'static str> {
    (size >= MAX_ATTRIBUTE_FILE_SIZE).then_some("is 100 MiB or larger, which git ignores")
}

/// Why git may read the attribute file or blob `data` in another way than gix, if it may: a line
/// of 2048 bytes or more (counting a carriage return before the newline), which git ignores; a
/// NUL byte, at which git stops reading a blob, or a line of a file; a byte order mark at the
/// start, of which git removes only the one of UTF-8, and only from files; or a pattern in quotes
/// that defines a macro, which gix ignores, or that may do so or have a NUL once its octal
/// escapes are resolved.
pub(crate) fn content_problem(data: &[u8]) -> Option<&'static str> {
    if let Some(problem) = size_problem(data.len() as u64) {
        return Some(problem);
    }
    if data.starts_with(b"\xef\xbb\xbf") {
        return Some("starts with a byte order mark, which git removes from files only");
    }
    if OTHER_BYTE_ORDER_MARKS
        .iter()
        .any(|mark| data.starts_with(mark))
    {
        return Some("starts with a byte order mark other than that of UTF-8, which git keeps");
    }
    if data.contains(&0) {
        return Some("has a NUL byte, at which git stops reading");
    }
    if data
        .split(|&byte| byte == b'\n')
        .any(|line| line.len() >= MAX_ATTRIBUTE_LINE_LENGTH)
    {
        return Some("has a line of 2048 bytes or more, which git ignores");
    }
    if data.split(|&byte| byte == b'\n').any(quotes_a_macro_or_nul) {
        return Some(
            "has a pattern in quotes that defines a macro or has an octal escape of an ASCII \
             character, which gix may read in another way than git",
        );
    }
    None
}

/// Whether git may read the pattern of `line`, which is in quotes, in another way than gix: git
/// resolves escapes first, and then takes a pattern that starts with `[attr]` for a macro
/// definition and ends it at a NUL. Escapes that stand for one of these characters are octal, so
/// any octal escape of an ASCII character counts.
fn quotes_a_macro_or_nul(line: &[u8]) -> bool {
    let Some(quoted) = line.trim_start().strip_prefix(b"\"") else {
        return false;
    };
    if quoted.starts_with(b"[attr]") {
        return true;
    }
    let mut rest = quoted;
    loop {
        rest = match rest {
            [] | [b'"', ..] => return false,
            [b'\\', b'0' | b'1', b'0'..=b'7', b'0'..=b'7', ..] => return true,
            [b'\\', _, rest @ ..] | [_, rest @ ..] => rest,
        };
    }
}

/// Why the system attribute file `data` may make git convert what gix does not, if it
/// may: a macro definition, or an attribute other than those that do not change what is written
/// ([`UNCONVERTING_ATTRIBUTES`] and `linguist-*`). Those are accepted with a value or unset only
/// (`diff=astextplain`, `-diff`): set (`diff`) or unspecified (`!diff`), they may stand for a
/// macro of that name that the repository's `.gitattributes` defines, which git applies to the
/// lines of these files too.
pub(crate) fn global_attribute_problem(data: &[u8]) -> Option<String> {
    system_attribute_problem(data, &does_not_convert)
}

/// Whether the attribute `name` in `state` does not change what is written.
fn does_not_convert(name: &str, state: gix::attrs::StateRef<'_>) -> bool {
    use gix::attrs::StateRef;

    (UNCONVERTING_ATTRIBUTES.contains(&name) || name.starts_with("linguist-"))
        && matches!(state, StateRef::Value(_) | StateRef::Unset)
}

/// As [`global_attribute_problem()`], where `is_harmless` tells for an attribute and its state
/// whether it changes nothing.
pub(crate) fn system_attribute_problem(
    data: &[u8],
    is_harmless: &dyn Fn(&str, gix::attrs::StateRef<'_>) -> bool,
) -> Option<String> {
    use gix::attrs::parse::Kind;

    for line in data.lines() {
        if line.trim_start().starts_with(b"[attr]") {
            return Some("defines a macro".into());
        }
    }
    for item in gix::attrs::parse(data) {
        let Ok((kind, assignments, _)) = item else {
            return Some("has a line that gix does not read".into());
        };
        if let Kind::Macro(_) = kind {
            return Some("defines a macro".into());
        }
        for assignment in assignments {
            let Ok(assignment) = assignment else {
                return Some("has a line that gix does not read".into());
            };
            let name = assignment.name.as_str();
            if !is_harmless(name, assignment.state) {
                return Some(format!(
                    "assigns the attribute '{name}', which may change what is written"
                ));
            }
        }
    }
    None
}

/// Leave the filter drivers of the configuration of `repo` without commands, and set
/// `core.safecrlf` to false, in memory only.
///
/// gix-status would run the `clean` driver of every file whose metadata, but not its size,
/// changed. Without commands, it runs nothing and compares such a file without its driver, and
/// the caller decides for which files `clean` runs. The names stay, as gix-status fails on a file
/// whose driver it does not find; [`name_drivers()`] adds those that no configuration has.
/// With `core.safecrlf=true`, a converter made from the copy would fail on a file whose line
/// endings do not survive a round trip, which git only checks when it writes objects.
pub(crate) fn without_drivers(repo: &gix::Repository) -> Result<gix::Repository, Error> {
    boolean(
        repo.config_snapshot().plumbing(),
        "core",
        None,
        "usenanosec",
    )
    .map_err(Error::Unsupported)?;
    let names = defined_drivers(&repo.config_snapshot());
    let mut repo = repo.clone();
    {
        let mut config = repo.config_snapshot_mut();
        config
            .set_raw_value("core.safecrlf", "false")
            .map_err(Error::boxed(Error::Status))?;
        loop {
            let ids: Vec<_> = config
                .sections_and_ids_by_name("filter")
                .into_iter()
                .flatten()
                .map(|(_, id)| id)
                .collect();
            if ids.is_empty() {
                break;
            }
            for id in ids {
                config.remove_section_by_id(id);
            }
        }
        config.commit().map_err(Error::boxed(Error::Status))?;
    }
    name_drivers(&mut repo, &names)?;
    Ok(repo)
}

/// Add filter drivers without commands to the configuration of `repo`, in memory only.
pub(crate) fn name_drivers<'a>(
    repo: &mut gix::Repository,
    names: impl IntoIterator<Item = &'a BString>,
) -> Result<(), Error> {
    let mut config = repo.config_snapshot_mut();
    for name in names {
        config
            .new_section("filter", Some(name.clone()))
            .map_err(Error::boxed(Error::Status))?;
    }
    config.commit().map_err(Error::boxed(Error::Status))?;
    Ok(())
}

/// The conversion attributes of a path that gitperoxide does not convert as git does.
pub(crate) enum Refusal {
    /// A `filter` attribute naming a driver that the configuration defines.
    Driver(BString),
    /// A `working-tree-encoding` attribute, in any state but unspecified.
    Encoding,
    /// An `ident` attribute for a blob with `$Id:` in it, which git replaces in more forms than
    /// gix does.
    ExpandedId,
}

impl Refusal {
    pub(crate) fn describe(&self, path: &BStr) -> String {
        match self {
            Refusal::Driver(name) => {
                format!("'{path}', to which the filter driver '{name}' applies")
            }
            Refusal::Encoding => format!("the 'working-tree-encoding' attribute of '{path}'"),
            Refusal::ExpandedId => format!(
                "the 'ident' attribute of '{path}', whose blob has '$Id:' in it, which git and gix \
                 replace in different forms"
            ),
        }
    }
}

/// Whether `path` is that of a `.gitattributes`.
pub(crate) fn is_attribute_file(path: &BStr) -> bool {
    path.rsplit_str("/").next() == Some(b".gitattributes")
}

/// The mode that lets gix read the blob of an entry with `mode` as an attribute or ignore file.
///
/// gix 0.92 looks only at entries of regular files that are not executable, where git reads the
/// blob whatever the mode is.
pub(crate) fn mode_to_read(mode: EntryMode) -> EntryMode {
    match mode {
        EntryMode::FILE_EXECUTABLE | EntryMode::SYMLINK => EntryMode::FILE,
        other => other,
    }
}

/// The mode with which gix uses the attribute or ignore file `path` of the index as git does where
/// it looks in the worktree first: one it reads ([`mode_to_read`]), or one it leaves out if a
/// directory is there, which git opens and takes for an empty file.
///
/// A file that may not be read counts for one that is not there, for git and for gix. Where the
/// file cannot be examined for another reason, gix fails if it needs the attributes, as it opens
/// the file.
pub(crate) fn mode_to_read_after_worktree(
    workdir: &Path,
    path: &BStr,
    mode: EntryMode,
) -> Result<EntryMode, Error> {
    let read = mode_to_read(mode);
    if read != EntryMode::FILE {
        return Ok(read);
    }
    let is_dir = std::fs::symlink_metadata(worktree_path(workdir, path)?)
        .is_ok_and(|metadata| metadata.is_dir());
    Ok(if is_dir {
        EntryMode::FILE_EXECUTABLE
    } else {
        read
    })
}

/// The attribute files of `index`, with modes for gix to read them from `source` as git does.
fn attribute_files(
    repo: &gix::Repository,
    index: &gix::index::State,
    source: Source,
) -> Result<gix::index::State, Error> {
    let workdir = repo
        .workdir()
        .filter(|_| matches!(source, Source::WorktreeThenIdMapping));
    let mut files = gix::index::State::new(index.object_hash());
    for entry in index.entries() {
        let path = entry.path(index);
        if is_attribute_file(path) {
            let mode = match workdir {
                Some(workdir) => mode_to_read_after_worktree(workdir, path, entry.mode)?,
                None => mode_to_read(entry.mode),
            };
            files.dangerously_push_entry(entry.stat, entry.id, entry.flags, mode, path);
        }
    }
    Ok(files)
}

/// The filter pipeline of gix without drivers, with the attributes of an index.
pub(crate) struct Converter<'repo> {
    repo: &'repo gix::Repository,
    pipeline: gix::filter::plumbing::Pipeline,
    stack: gix::worktree::Stack,
    selected: gix::attrs::search::Outcome,
}

impl<'repo> Converter<'repo> {
    /// Convert with the settings of `repo`, which should have no filter drivers
    /// ([`without_drivers`]), and with the attributes of `index` read from `source`.
    pub(crate) fn new(
        repo: &'repo gix::Repository,
        index: &gix::index::State,
        source: Source,
    ) -> Result<Converter<'repo>, Error> {
        let mut options =
            gix::filter::Pipeline::options(repo).map_err(Error::boxed(Error::Attributes))?;
        // Never run a driver, whatever the configuration says.
        options.drivers.clear();
        let pipeline =
            gix::filter::plumbing::Pipeline::new(Default::default(), repo.object_hash(), options);
        let stack = repo
            .attributes_only(&attribute_files(repo, index, source)?, source)
            .map_err(Error::boxed(Error::Attributes))?
            .detach();
        // Made before any attribute is known, as gix's pipeline does: macros are looked up again
        // only when the number of known names changes, so that with the names of the global file
        // known, a macro that the root `.gitattributes` defines again would keep its first
        // definition.
        let mut selected = gix::attrs::search::Outcome::default();
        selected.initialize_with_selection(
            &Default::default(),
            ["filter", "ident", "working-tree-encoding"],
        );
        Ok(Converter {
            repo,
            pipeline,
            stack,
            selected,
        })
    }

    /// Why the blob at `path` cannot be converted as git converts it, if it cannot. `drivers` are
    /// the names of the filter drivers that the configuration defines. `has_id` tells whether the
    /// blob has `$Id:` in it; it is called only where `ident` applies.
    pub(crate) fn refusal(
        &mut self,
        path: &BStr,
        drivers: &HashSet<BString>,
        has_id: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<Option<Refusal>, Error> {
        let (refusal, driver) = self.examine(path, drivers, false, has_id)?;
        Ok(refusal.or(driver.map(Refusal::Driver)))
    }

    /// Like [`Converter::refusal`], where filter drivers are run: return the refusal, or else
    /// the name of the driver that applies, if any. The other attributes are checked whatever
    /// the driver.
    pub(crate) fn refusal_and_driver(
        &mut self,
        path: &BStr,
        drivers: &HashSet<BString>,
        has_id: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<(Option<Refusal>, Option<BString>), Error> {
        self.examine(path, drivers, true, has_id)
    }

    /// The refusal of `path`, counting a driver as one unless `run_drivers`, and the driver.
    fn examine(
        &mut self,
        path: &BStr,
        drivers: &HashSet<BString>,
        run_drivers: bool,
        has_id: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<(Option<Refusal>, Option<BString>), Error> {
        use gix::attrs::StateRef;

        self.selected.reset();
        self.stack
            .at_entry(path, None, &self.repo.objects)
            .map_err(Error::boxed(Error::Attributes))?
            .matching_attributes(&mut self.selected);
        let mut ident = false;
        let mut driver = None;
        for found in self.selected.iter_selected() {
            let state = found.assignment.state;
            let refusal = match found.assignment.name.as_str() {
                // git looks drivers up by their exact name: `filter=LFS` names no driver where
                // the configuration has `[filter "lfs"]` only.
                "filter" => match state {
                    StateRef::Value(name) if drivers.contains(name.as_bstr()) => {
                        let name = name.as_bstr().to_owned();
                        if run_drivers {
                            driver = Some(name);
                            None
                        } else {
                            Some(Refusal::Driver(name))
                        }
                    }
                    _ => None,
                },
                "working-tree-encoding" => {
                    (!matches!(state, StateRef::Unspecified)).then_some(Refusal::Encoding)
                }
                _ => match state {
                    StateRef::Set => {
                        ident = true;
                        None
                    }
                    _ => None,
                },
            };
            if refusal.is_some() {
                return Ok((refusal, None));
            }
        }
        Ok(((ident && has_id()?).then_some(Refusal::ExpandedId), driver))
    }

    /// Whether any of `filter`, `ident` and `working-tree-encoding` is set, unset or has a value
    /// for `path`.
    pub(crate) fn has_conversion_attributes(&mut self, path: &BStr) -> Result<bool, Error> {
        self.selected.reset();
        self.stack
            .at_entry(path, None, &self.repo.objects)
            .map_err(Error::boxed(Error::Attributes))?
            .matching_attributes(&mut self.selected);
        Ok(self
            .selected
            .iter_selected()
            .any(|found| !matches!(found.assignment.state, gix::attrs::StateRef::Unspecified)))
    }

    /// Convert `data`, the content of the worktree file at `path` once a filter driver cleaned
    /// it, as git stores it. `index_blob` reads the blob of the index entry into a buffer, if there
    /// is one. It is called where `text=auto` needs it: a blob with CRLF in it keeps its line
    /// endings.
    pub(crate) fn convert_to_git(
        &mut self,
        data: &[u8],
        path: &BStr,
        index_blob: &mut dyn FnMut(&mut Vec<u8>) -> gix::Result<Option<()>>,
    ) -> Result<Vec<u8>, Error> {
        use gix::filter::plumbing::pipeline::convert::ToGitOutcome;
        use std::io::Read as _;

        let entry = self
            .stack
            .at_entry(path, None, &self.repo.objects)
            .map_err(Error::boxed(Error::Attributes))?;
        let rela_path = gix::path::from_bstr(path).map_err(Error::boxed(Error::Attributes))?;
        let converted = self
            .pipeline
            .convert_to_git(
                data,
                &rela_path,
                &mut |_, attributes| {
                    entry.matching_attributes(attributes);
                },
                &mut |buf| {
                    buf.clear();
                    index_blob(buf)
                },
            )
            .map_err(Error::boxed(Error::Attributes))?;
        let mut out = Vec::new();
        match converted {
            ToGitOutcome::Unchanged(mut data) => data
                .read_to_end(&mut out)
                .map_err(Error::Worktree)
                .map(drop)?,
            ToGitOutcome::Buffer(data) => out.extend_from_slice(data),
            ToGitOutcome::Process(_) => {
                return Err(Error::Attributes(
                    "a filter driver was asked to convert, though none is configured".into(),
                ));
            }
        }
        Ok(out)
    }

    /// Convert the blob `data` of `path` for the worktree. `changed` tells whether the result
    /// differs from `data`.
    pub(crate) fn convert_to_worktree(
        &mut self,
        data: &[u8],
        path: &BStr,
    ) -> Result<(Vec<u8>, bool), Error> {
        use gix::filter::plumbing::pipeline::convert::ToWorktreeOutcome;

        let entry = self
            .stack
            .at_entry(path, None, &self.repo.objects)
            .map_err(Error::boxed(Error::Attributes))?;
        let converted = self
            .pipeline
            .convert_to_worktree(
                data,
                path,
                &mut |_, attributes| {
                    entry.matching_attributes(attributes);
                },
                Default::default(),
            )
            .map_err(Error::boxed(Error::Attributes))?;
        match converted {
            ToWorktreeOutcome::Unchanged(data) => Ok((data.to_vec(), false)),
            ToWorktreeOutcome::Buffer(data) => Ok((data.to_vec(), true)),
            ToWorktreeOutcome::Process(_) => Err(Error::Attributes(
                "a filter driver was asked to convert, though none is configured".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attribute_source_in_the_environment_is_not_supported() {
        assert!(matches!(
            check_attribute_source_variable(Some(std::ffi::OsStr::new("HEAD"))),
            Err(Error::Unsupported(message)) if message.contains("GIT_ATTR_SOURCE")
        ));
        assert!(matches!(
            check_attribute_source_variable(Some(std::ffi::OsStr::new(""))),
            Err(Error::Unsupported(_))
        ));
        assert!(check_attribute_source_variable(None).is_ok());
    }

    #[test]
    fn attribute_files_that_git_reads_in_another_way() {
        let line = |length: usize| {
            let mut line = b"a ".to_vec();
            line.resize(length, b'x');
            line
        };
        assert_eq!(content_problem(b"* text eol=crlf\n"), None);
        assert_eq!(content_problem(b""), None);
        let mut long = line(2047);
        long.extend_from_slice(b"\nb text\n");
        assert_eq!(content_problem(&long), None, "2047 bytes");
        assert!(content_problem(&line(2048)).is_some(), "2048 bytes");
        let mut with_cr = line(2047);
        with_cr.push(b'\r');
        assert!(content_problem(&with_cr).is_some(), "2047 bytes and a CR");
        let mut comment = b"#".to_vec();
        comment.resize(3000, b' ');
        assert!(content_problem(&comment).is_some(), "a long comment");
        assert!(content_problem(b"#x\0\n* text\n").is_some(), "NUL");
        assert!(content_problem(b"\xef\xbb\xbf* text\n").is_some(), "BOM");
        assert!(content_problem(b"\x84\x31\x95\x33* text\n").is_some());
        for quoted in [
            r#""[attr]m z" text"#,
            "a b\n \"\\133attr]m\" text\r\n",
            r#""[\141ttr]m z" text"#,
            r#""[attr\135m z" text"#,
            r#""\133attr\135m z" text"#,
            r#""a\000z" text"#,
            r#""\\\101" text"#,
        ] {
            assert!(content_problem(quoted.as_bytes()).is_some(), "{quoted}");
        }
        for quoted in [
            r#""a [attr] b" text"#,
            r#""\343\201\202[[]1].txt" text"#,
            r#""\\101" text"#,
            r#""a" text\101"#,
            r#""a\"#,
        ] {
            assert_eq!(content_problem(quoted.as_bytes()), None, "{quoted}");
        }
        assert_eq!(content_problem(b"[attr]m text\n\"a\\tb\" m\n"), None);
        assert_eq!(size_problem(100 * 1024 * 1024 - 1), None);
        assert!(size_problem(100 * 1024 * 1024).is_some());
    }

    #[test]
    fn system_attribute_files_may_assign_unconverting_attributes() {
        for accepted in [
            "*.doc diff=astextplain\n*.DOC diff=astextplain\n",
            "a -diff merge=union -delta whitespace=fix conflict-marker-size=10\n",
            "a linguist-generated=true -linguist-vendored\n",
            "# comment\n\n*.pdf diff=astextplain\r\n",
            "a export-subst=x -export-ignore\n",
        ] {
            assert_eq!(
                global_attribute_problem(accepted.as_bytes()),
                None,
                "{accepted}"
            );
        }
        for refused in [
            "* text\n",
            "* -text\n",
            "* !text\n",
            "* text=auto\n",
            "a eol=crlf\n",
            "a filter=lfs\n",
            "a ident\n",
            "a working-tree-encoding=UTF-16\n",
            "a crlf\n",
            "a mymacro\n",
            "a binary\n",
            "[attr]mymacro text eol=crlf\n",
            "  [attr]x diff\n",
            // A macro of the repository may have these names.
            "a diff\n",
            "a !diff\n",
            "a linguist-x\n",
            "a export-ignore\n",
            "!a diff=x\n",
        ] {
            assert!(
                global_attribute_problem(refused.as_bytes()).is_some(),
                "{refused}"
            );
        }
    }
}

//! `.gitmodules`, read as git reads it when it checks the submodules of a push or adds them.
//!
//! git reads these files with its configuration parser and a callback of its own
//! (`parse_config()` in submodule-config.c), which differ from reading them as configuration with
//! gix: a broken file is read up to the error, and some values end the reading or make git fail.

use std::collections::HashMap;

use gix::bstr::{BStr, BString, ByteSlice};

use crate::git_config::git_bool;

/// Why reading stopped early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Halt {
    /// A line git cannot read, or a value its callback refuses: git reports a bad line, and stops
    /// reading the file.
    BadLine,
    /// A value on which git fails at once.
    Fatal(String),
}

/// What receives each entry: the variable and its value, if it has one.
pub(crate) type Receiver<'a> = dyn FnMut(&BStr, Option<&BStr>) -> Result<(), Halt> + 'a;

/// Parse `input` as git's configuration parser does (`git_parse_source()` in config.c), without
/// includes, and pass each `section[.subsection].key` and value to `entry`, in order. The section
/// and key are in lower case; a subsection keeps its case.
///
/// Entries before a line that cannot be read are passed on.
pub(crate) fn parse(input: &[u8], entry: &mut Receiver<'_>) -> Result<(), Halt> {
    let mut reader = Reader {
        input,
        pos: 0,
        eof: false,
    };
    let mut var = BString::default();
    let mut base_len = 0;
    let mut comment = false;
    let mut bom: &[u8] = b"\xef\xbb\xbf";
    let mut bom_started = false;
    loop {
        let c = reader.next();
        if !bom.is_empty() {
            if c == bom[0] {
                bom = &bom[1..];
                bom_started = true;
                continue;
            }
            if bom_started {
                return Err(Halt::BadLine);
            }
            bom = &[];
        }
        if c == b'\n' {
            if reader.eof {
                return Ok(());
            }
            comment = false;
            continue;
        }
        if comment {
            continue;
        }
        if is_space(c) {
            continue;
        }
        if c == b'#' || c == b';' {
            comment = true;
            continue;
        }
        if c == b'[' {
            var.clear();
            if reader.base_var(&mut var).is_none() || var.is_empty() {
                return Err(Halt::BadLine);
            }
            var.push(b'.');
            base_len = var.len();
            continue;
        }
        if !c.is_ascii_alphabetic() {
            return Err(Halt::BadLine);
        }
        var.truncate(base_len);
        var.push(c.to_ascii_lowercase());
        let value = reader.key_and_value(&mut var).ok_or(Halt::BadLine)?;
        entry(var.as_bstr(), value.as_ref().map(|value| value.as_bstr()))?;
    }
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

fn is_key_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'-'
}

struct Reader<'a> {
    input: &'a [u8],
    pos: usize,
    eof: bool,
}

impl Reader<'_> {
    /// The next character, with `\r\n` read as `\n`, and `\n` at the end of the input.
    fn next(&mut self) -> u8 {
        let Some(&c) = self.input.get(self.pos) else {
            self.eof = true;
            return b'\n';
        };
        self.pos += 1;
        if c == b'\r' && self.input.get(self.pos) == Some(&b'\n') {
            self.pos += 1;
            return b'\n';
        }
        c
    }

    /// The rest of a key after its first character, which `name` ends with, and its value: `None`
    /// for a key without one. `None` for a line git cannot read.
    fn key_and_value(&mut self, name: &mut BString) -> Option<Option<BString>> {
        let mut c;
        loop {
            c = self.next();
            if self.eof || !is_key_char(c) {
                break;
            }
            name.push(c.to_ascii_lowercase());
        }
        while c == b' ' || c == b'\t' {
            c = self.next();
        }
        if c == b'\n' {
            return Some(None);
        }
        if c != b'=' {
            return None;
        }
        self.value().map(Some)
    }

    /// A value after its `=`, as git's `parse_value()` reads it.
    fn value(&mut self) -> Option<BString> {
        let mut value = BString::default();
        let mut quote = false;
        let mut comment = false;
        let mut trim_len = 0;
        loop {
            let mut c = self.next();
            if c == b'\n' {
                if quote {
                    return None;
                }
                if trim_len != 0 {
                    value.truncate(trim_len);
                }
                return Some(value);
            }
            if comment {
                continue;
            }
            if is_space(c) && !quote {
                if trim_len == 0 {
                    trim_len = value.len();
                }
                if !value.is_empty() {
                    value.push(c);
                }
                continue;
            }
            if !quote && (c == b';' || c == b'#') {
                comment = true;
                continue;
            }
            trim_len = 0;
            if c == b'\\' {
                c = match self.next() {
                    b'\n' => continue,
                    b't' => b'\t',
                    b'b' => 0x08,
                    b'n' => b'\n',
                    c @ (b'\\' | b'"') => c,
                    _ => return None,
                };
                value.push(c);
                continue;
            }
            if c == b'"' {
                quote = !quote;
                continue;
            }
            value.push(c);
        }
    }

    /// The name of a section after its `[`, in lower case, with `.` and the subsection if there
    /// is one. `None` for a line git cannot read.
    fn base_var(&mut self, name: &mut BString) -> Option<()> {
        loop {
            let c = self.next();
            if self.eof {
                return None;
            }
            if c == b']' {
                return Some(());
            }
            if is_space(c) {
                return self.subsection(name, c);
            }
            if !is_key_char(c) && c != b'.' {
                return None;
            }
            name.push(c.to_ascii_lowercase());
        }
    }

    fn subsection(&mut self, name: &mut BString, mut c: u8) -> Option<()> {
        loop {
            if c == b'\n' {
                return None;
            }
            c = self.next();
            if !is_space(c) {
                break;
            }
        }
        if c != b'"' {
            return None;
        }
        name.push(b'.');
        loop {
            let mut c = self.next();
            if c == b'\n' {
                return None;
            }
            if c == b'"' {
                break;
            }
            if c == b'\\' {
                c = self.next();
                if c == b'\n' {
                    return None;
                }
            }
            name.push(c);
        }
        (self.next() == b']').then_some(())
    }
}

/// Where a `.gitmodules` was read from, which decides how git treats its values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    /// The file of a commit: the first value of a submodule counts, and a broken line ends the
    /// reading with what was read before it.
    Commit,
    /// The file in the worktree: the last value counts, and git fails on a broken line.
    WorktreeFile,
    /// The file of the index or of `HEAD`, read in place of a missing worktree file: the last value
    /// counts, and a broken line ends the reading.
    WorktreeBlob,
}

impl Source {
    fn overwrite(self) -> bool {
        self != Source::Commit
    }
}

#[derive(Debug, Default)]
struct Submodule {
    name: BString,
    path: Option<BString>,
    update: bool,
    shallow: bool,
    fetch_recurse: bool,
    /// Whether `ignore` is `all`; `None` without a value that git knows.
    ignore_all: Option<bool>,
}

/// The submodules of one `.gitmodules`.
#[derive(Debug, Default)]
pub(crate) struct Gitmodules {
    submodules: Vec<Submodule>,
    by_name: HashMap<BString, usize>,
    by_path: HashMap<BString, usize>,
}

impl Gitmodules {
    /// Read `input`, from `source`. An error is a value on which git fails.
    pub(crate) fn read(input: &[u8], source: Source) -> Result<Gitmodules, String> {
        let mut modules = Gitmodules::default();
        let result = parse(input, &mut |var, value| modules.entry(var, value, source));
        match result {
            Ok(()) => Ok(modules),
            Err(Halt::Fatal(message)) => Err(message),
            Err(Halt::BadLine) if source == Source::WorktreeFile => {
                Err("a line of .gitmodules that git cannot read".into())
            }
            Err(Halt::BadLine) => Ok(modules),
        }
    }

    /// The name of the submodule at `path`. With several, the last one counts, as in git.
    pub(crate) fn name_of(&self, path: &BStr) -> Option<&BStr> {
        self.by_path
            .get(path)
            .map(|&index| self.submodules[index].name.as_bstr())
    }

    /// Whether `submodule.<name>.ignore` is `all` for the submodule at `path`.
    pub(crate) fn ignores_all(&self, path: &BStr) -> bool {
        self.by_path
            .get(path)
            .is_some_and(|&index| self.submodules[index].ignore_all == Some(true))
    }

    /// Whether there is a submodule called `name`.
    pub(crate) fn has(&self, name: &BStr) -> bool {
        self.by_name.contains_key(name)
    }

    /// The submodule called `name`: `None` if there is none, and `Some(None)` if it has no path.
    pub(crate) fn path_of(&self, name: &BStr) -> Option<Option<&BStr>> {
        self.by_name.get(name).map(|&index| {
            self.submodules[index]
                .path
                .as_ref()
                .map(|path| path.as_bstr())
        })
    }

    /// git's `parse_config()`.
    fn entry(&mut self, var: &BStr, value: Option<&BStr>, source: Source) -> Result<(), Halt> {
        let Some((name, item)) = name_and_item(var) else {
            return Ok(());
        };
        let index = match self.by_name.get(name) {
            Some(&index) => index,
            None => {
                self.submodules.push(Submodule {
                    name: name.to_owned(),
                    ..Submodule::default()
                });
                let index = self.submodules.len() - 1;
                self.by_name.insert(name.to_owned(), index);
                index
            }
        };
        let overwrite = source.overwrite();
        let submodule = &mut self.submodules[index];
        match item.as_bytes() {
            b"path" => {
                let value = value.ok_or(Halt::BadLine)?;
                if value.starts_with(b"-") || (!overwrite && submodule.path.is_some()) {
                    return Ok(());
                }
                if let Some(old) = submodule.path.replace(value.to_owned()) {
                    self.by_path.remove(&old);
                }
                self.by_path.insert(value.to_owned(), index);
            }
            b"fetchrecursesubmodules" => {
                if !overwrite && submodule.fetch_recurse {
                    return Ok(());
                }
                submodule.fetch_recurse = true;
                let known = git_bool(value).is_some() || value == Some(b"on-demand".as_bstr());
                // git fails only for the worktree's file.
                if !known && source != Source::Commit {
                    return Err(Halt::Fatal(format!(
                        "a value of submodule.{name}.fetchRecurseSubmodules that git does not read"
                    )));
                }
            }
            b"ignore" => {
                let value = value.ok_or(Halt::BadLine)?;
                if (overwrite || submodule.ignore_all.is_none())
                    && matches!(value.as_bytes(), b"untracked" | b"dirty" | b"all" | b"none")
                {
                    submodule.ignore_all = Some(value == "all");
                }
            }
            b"url" | b"branch" => {
                value.ok_or(Halt::BadLine)?;
            }
            b"update" => {
                let value = value.ok_or(Halt::BadLine)?;
                if !overwrite && submodule.update {
                    return Ok(());
                }
                if !matches!(
                    value.as_bytes(),
                    b"none" | b"checkout" | b"rebase" | b"merge"
                ) {
                    return Err(Halt::Fatal(format!(
                        "a value of submodule.{name}.update that git does not read or that runs a \
                         command"
                    )));
                }
                submodule.update = true;
            }
            b"shallow" => {
                if !overwrite && submodule.shallow {
                    return Ok(());
                }
                if git_bool(value).is_none() {
                    return Err(Halt::Fatal(format!(
                        "a value of submodule.{name}.shallow that is not a boolean"
                    )));
                }
                submodule.shallow = true;
            }
            _ => {}
        }
        Ok(())
    }
}

/// The name and the item of `submodule.<name>.<item>`, unless the name is one git ignores.
fn name_and_item(var: &BStr) -> Option<(&BStr, &BStr)> {
    let rest = var.strip_prefix(b"submodule.")?;
    let dot = rest.rfind_byte(b'.')?;
    let name = rest[..dot].as_bstr();
    (is_valid_name(name)).then(|| (name, rest[dot + 1..].as_bstr()))
}

/// git's `check_submodule_name()`: not empty, and no `..` as a component, with `/` and `\` as
/// separators on every platform.
fn is_valid_name(name: &BStr) -> bool {
    !name.is_empty()
        && !name
            .split(|&byte| byte == b'/' || byte == b'\\')
            .any(|component| component == b"..")
}

#[cfg(test)]
mod tests {
    use super::*;

    type Entries = Vec<(String, Option<String>)>;

    fn entries(input: &str) -> (Entries, Result<(), Halt>) {
        let mut seen = Vec::new();
        let result = parse(input.as_bytes(), &mut |var, value| {
            seen.push((var.to_string(), value.map(|value| value.to_string())));
            Ok(())
        });
        (seen, result)
    }

    fn pairs(list: &[(&str, Option<&str>)]) -> Vec<(String, Option<String>)> {
        list.iter()
            .map(|(var, value)| (var.to_string(), value.map(str::to_owned)))
            .collect()
    }

    #[test]
    fn configuration_is_parsed_as_git_parses_it() {
        let (seen, result) = entries(
            "\u{feff}# comment\n[Submodule \"Sub \\\"x\\\"\"]\n\tPath = a b  ; c\n\turl=\"x;y\" \
             \n\tflag\n[core.Sub]\nk = 1\\\n2\r\n[s] v = \"a\\tb\\\\\"\n",
        );
        assert_eq!(result, Ok(()));
        assert_eq!(
            seen,
            pairs(&[
                ("submodule.Sub \"x\".path", Some("a b")),
                ("submodule.Sub \"x\".url", Some("x;y")),
                ("submodule.Sub \"x\".flag", None),
                ("core.sub.k", Some("12")),
                ("s.v", Some("a\tb\\")),
            ])
        );
    }

    #[test]
    fn entries_before_a_broken_line_are_read() {
        for (input, before) in [
            ("[a]\nk = 1\n[b\nk = 2\n", 1),
            ("[a]\nk = 1\nk = \"open\nk = 3\n", 1),
            ("[a]\nk = 1\nk = \\q\n", 1),
            ("[a]\nk = 1\n1k = 2\n", 1),
            ("[a]\nk = 1\nk 2\n", 1),
            ("[a \"x]\n", 0),
            ("[a \"x\" ]\n", 0),
            ("[]\n", 0),
            ("\u{feff}\u{feff}[a]\n", 0),
        ] {
            let (seen, result) = entries(input);
            assert_eq!(result, Err(Halt::BadLine), "{input:?}");
            assert_eq!(seen.len(), before, "{input:?}");
        }
        let (seen, result) = entries("k = 1\n");
        assert_eq!((seen, result), (pairs(&[("k", Some("1"))]), Ok(())));
    }

    fn read(input: &str, source: Source) -> Result<Gitmodules, String> {
        Gitmodules::read(input.as_bytes(), source)
    }

    #[test]
    fn the_first_path_of_a_commit_and_the_last_of_the_worktree_count() {
        let input = "[submodule \"s\"]\n\tpath = a\n\tpath = b\n";
        let commit = read(input, Source::Commit).unwrap();
        assert_eq!(commit.path_of("s".into()), Some(Some("a".into())));
        assert_eq!(commit.name_of("a".into()), Some("s".into()));
        assert_eq!(commit.name_of("b".into()), None);
        let worktree = read(input, Source::WorktreeFile).unwrap();
        assert_eq!(worktree.path_of("s".into()), Some(Some("b".into())));
        assert_eq!(worktree.name_of("a".into()), None);
    }

    #[test]
    fn the_last_submodule_with_a_path_counts() {
        let input = "[submodule \"zz\"]\n\tpath = sub\n[submodule \"aa\"]\n\tpath = sub\n";
        let modules = read(input, Source::Commit).unwrap();
        assert_eq!(modules.name_of("sub".into()), Some("aa".into()));
    }

    #[test]
    fn a_submodule_exists_once_one_of_its_values_is_read() {
        let modules = read(
            "[submodule \"header\"]\n[submodule \"other\"]\n\tunknown = 1\n[submodule \"..\"]\n\t\
             path = x\n[submodule \"a/../b\"]\n\tpath = y\n[submodule \"\"]\n\tpath = z\n",
            Source::WorktreeFile,
        )
        .unwrap();
        assert!(!modules.has("header".into()));
        assert_eq!(modules.path_of("other".into()), Some(None));
        assert!(!modules.has("..".into()));
        assert!(!modules.has("a/../b".into()));
        assert_eq!(modules.name_of("x".into()), None);
        assert_eq!(modules.name_of("z".into()), None);
        let modules = read("[submodule \"a..b\"]\n\tpath = x\n", Source::Commit).unwrap();
        assert_eq!(modules.name_of("x".into()), Some("a..b".into()));
    }

    #[test]
    fn values_that_end_the_reading_or_fail() {
        // A key without a value ends the reading of a commit's file.
        for item in ["path", "url", "ignore", "branch", "update"] {
            let input = format!("[submodule \"s\"]\n\t{item}\n\tpath = a\n");
            let modules = read(&input, Source::Commit).unwrap();
            assert_eq!(modules.path_of("s".into()), Some(None), "{item}");
            assert!(read(&input, Source::WorktreeFile).is_err(), "{item}");
            let modules = read(&input, Source::WorktreeBlob).unwrap();
            assert_eq!(modules.path_of("s".into()), Some(None), "{item}");
        }
        for input in [
            "[submodule \"s\"]\n\tupdate = !true\n",
            "[submodule \"s\"]\n\tupdate = bogus\n",
            "[submodule \"s\"]\n\tshallow = maybe\n",
        ] {
            assert!(read(input, Source::Commit).is_err(), "{input}");
            assert!(read(input, Source::WorktreeBlob).is_err(), "{input}");
        }
        let input = "[submodule \"s\"]\n\tfetchRecurseSubmodules = bogus\n\tpath = a\n";
        assert!(read(input, Source::Commit).is_ok());
        assert!(read(input, Source::WorktreeFile).is_err());
        // A commit's file reads only the first of these.
        let input = "[submodule \"s\"]\n\tupdate = merge\n\tupdate = bogus\n\tshallow = true\n\t\
                     shallow = maybe\n\tfetchRecurseSubmodules = on-demand\n\t\
                     fetchRecurseSubmodules = bogus\n";
        assert!(read(input, Source::Commit).is_ok());
        assert!(read(input, Source::WorktreeFile).is_err());
        // Without a value, a boolean is true.
        assert!(read("[submodule \"s\"]\n\tshallow\n", Source::WorktreeFile).is_ok());
        // A path that looks like an option is passed over.
        let modules = read("[submodule \"s\"]\n\tpath = -x\n", Source::Commit).unwrap();
        assert_eq!(modules.path_of("s".into()), Some(None));
    }

    #[test]
    fn broken_lines_fail_only_for_the_worktree_file() {
        let input = "[submodule \"s\"]\n\tpath = a\n[submodule \"t\"\n";
        let modules = read(input, Source::Commit).unwrap();
        assert_eq!(modules.path_of("s".into()), Some(Some("a".into())));
        assert!(read(input, Source::WorktreeBlob).is_ok());
        assert!(read(input, Source::WorktreeFile).is_err());
    }

    #[test]
    fn old_style_subsections_are_in_lower_case() {
        let modules = read("[submodule.Sub]\n\tpath = a\n", Source::Commit).unwrap();
        assert_eq!(modules.name_of("a".into()), Some("sub".into()));
    }
}

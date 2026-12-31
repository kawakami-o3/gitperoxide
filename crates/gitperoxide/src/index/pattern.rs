//! Patterns that select paths, as git's pathspecs do.
//!
//! They are read and matched here rather than with [`gix::pathspec`], which takes them relative to
//! the current directory of the process, reports only the first of several patterns that match,
//! and reads some of them in another way than git, such as `/` and `:!(top)x`.

use gix::bstr::{BStr, BString, ByteSlice};
use gix::glob::wildmatch;

use super::Error;
use super::names::composed;

/// A list of patterns, of which the ones that exclude paths apply to what the others select.
#[derive(Debug)]
pub(super) struct Patterns(Vec<Pattern>);

#[derive(Debug, PartialEq, Eq)]
struct Pattern {
    /// The pattern as it was given.
    given: BString,
    /// The path without magic, relative to the root of the worktree. It keeps a `/` at its end,
    /// and is empty for the root.
    path: BString,
    /// How much of `path` comes before the first wildcard: `usize::MAX` if none is special. See
    /// [`Pattern::literal_len`].
    literal: usize,
    exclude: bool,
    /// `*` does not match `/`.
    glob: bool,
    /// `:(icase)`
    icase: bool,
    /// Whether ASCII case is ignored, by `icase` or since the pattern excludes and the filesystem
    /// ignores it.
    fold: bool,
}

impl Patterns {
    /// Read `given`. Without a pattern that selects paths, there is one more that selects all.
    ///
    /// With `ignore_case`, patterns that exclude ignore case: leaving out less than what was
    /// meant is worse than leaving out more.
    pub(super) fn new(
        given: &[BString],
        ignore_case: bool,
        compose: impl Fn(&BStr) -> BString,
    ) -> Result<Patterns, Error> {
        let mut patterns = given
            .iter()
            .map(|given| {
                let mut pattern = Pattern::new(given.as_bstr(), cfg!(windows))?;
                pattern.path = compose(pattern.path.as_bstr());
                pattern.find_wildcard();
                pattern.fold = pattern.icase || (pattern.exclude && ignore_case);
                Ok(pattern)
            })
            .collect::<Result<Vec<_>, Error>>()?;
        if patterns.iter().all(|pattern| pattern.exclude) {
            patterns.push(Pattern::everything());
        }
        Ok(Patterns(patterns))
    }

    /// A place to note for each pattern whether it matched.
    pub(super) fn unseen(&self) -> Vec<bool> {
        vec![false; self.0.len()]
    }

    /// Whether `name` is selected. `is_dir` is whether it is a directory, or a submodule.
    pub(super) fn select(&self, name: &BStr, is_dir: bool) -> bool {
        self.match_any(name, is_dir) && !self.exclude(name, is_dir)
    }

    /// Whether a pattern matches `name`, whether it is excluded or not.
    pub(super) fn match_any(&self, name: &BStr, is_dir: bool) -> bool {
        self.selecting()
            .any(|(_, pattern)| pattern.matches(name, is_dir))
    }

    /// Note the patterns that match `name`, whether it is excluded or not.
    pub(super) fn note(&self, name: &BStr, is_dir: bool, seen: &mut [bool]) {
        for (index, pattern) in self.selecting() {
            seen[index] |= pattern.matches(name, is_dir);
        }
    }

    /// Whether `name` is excluded.
    pub(super) fn exclude(&self, name: &BStr, is_dir: bool) -> bool {
        self.excluding()
            .any(|pattern| pattern.matches(name, is_dir))
    }

    /// Whether everything below the directory `dir` is excluded. A wildcard that matches the
    /// name of the directory says nothing about what is below.
    pub(super) fn exclude_below(&self, dir: &BStr) -> bool {
        self.excluding()
            .any(|pattern| pattern.matches_literally(dir, true))
    }

    /// Whether something below the directory `dir` may be selected, leaving aside what is
    /// excluded.
    pub(super) fn reach_below(&self, dir: &BStr) -> bool {
        self.selecting()
            .any(|(_, pattern)| pattern.reaches_below(dir))
    }

    /// Note the patterns that may match something below the directory `dir`.
    pub(super) fn note_below(&self, dir: &BStr, seen: &mut [bool]) {
        for (index, pattern) in self.selecting() {
            seen[index] |= pattern.reaches_below(dir);
        }
    }

    /// Note the patterns that are the path of the directory `dir`, which has been looked at, as git
    /// does not mind if there is nothing to add in it.
    pub(super) fn note_entered(&self, dir: &BStr, seen: &mut [bool]) {
        for (index, named) in self.named() {
            seen[index] |= named.is_plain && named.whole == dir;
        }
    }

    /// Whether a pattern is `path`, but for a `/` at its end.
    pub(super) fn name_exactly(&self, path: &BStr) -> bool {
        self.selecting()
            .any(|(_, pattern)| trimmed(pattern.path.as_bstr()) == path)
    }

    /// The patterns that select paths, with their index in what [`Patterns::unseen`] returns.
    pub(super) fn named(&self) -> impl Iterator<Item = (usize, Named<'_>)> {
        self.selecting().map(|(index, pattern)| {
            let literal = pattern.path[..pattern.literal_len()].as_bstr();
            let has_wildcard = literal.len() < pattern.path.len();
            let whole = if has_wildcard {
                literal[..literal.rfind_byte(b'/').unwrap_or(0)].as_bstr()
            } else {
                trimmed(literal)
            };
            (
                index,
                Named {
                    given: pattern.given.as_bstr(),
                    path: pattern.path.as_bstr(),
                    literal,
                    whole,
                    icase: pattern.icase,
                    is_plain: !has_wildcard && !pattern.glob && !pattern.icase,
                },
            )
        })
    }

    fn selecting(&self) -> impl Iterator<Item = (usize, &Pattern)> {
        self.0
            .iter()
            .enumerate()
            .filter(|(_, pattern)| !pattern.exclude)
    }

    fn excluding(&self) -> impl Iterator<Item = &Pattern> {
        self.0.iter().filter(|pattern| pattern.exclude)
    }
}

/// Patterns that select among paths that are known, of which each pattern has to match one.
pub(crate) struct Selection {
    patterns: Patterns,
    seen: Vec<bool>,
    precompose: bool,
}

impl Selection {
    /// Read `given`, with `core.ignoreCase` and `core.precomposeUnicode`.
    pub(crate) fn new(
        given: &[BString],
        ignore_case: bool,
        precompose: bool,
    ) -> Result<Selection, Error> {
        let patterns = Patterns::new(given, ignore_case, |path| {
            composed(path, precompose).into_owned()
        })?;
        Ok(Selection {
            seen: patterns.unseen(),
            patterns,
            precompose,
        })
    }

    /// Whether `path` is selected. `is_dir` is whether it is a submodule.
    pub(crate) fn select(&mut self, path: &BStr, is_dir: bool) -> bool {
        let name = composed(path, self.precompose);
        self.patterns.note(&name, is_dir, &mut self.seen);
        self.patterns.select(&name, is_dir)
    }

    /// Whether `path` would be selected, which does not count as a match.
    pub(crate) fn would_select(&self, path: &BStr, is_dir: bool) -> bool {
        self.patterns
            .select(&composed(path, self.precompose), is_dir)
    }

    /// Like [`Self::check_matched()`], also for a pattern that names the root, or the one that only
    /// patterns to exclude imply.
    pub(crate) fn check_each_matched(&self) -> Result<(), Error> {
        match self.patterns.named().find(|(index, _)| !self.seen[*index]) {
            Some((_, named)) => Err(Error::Unmatched(named.given.to_owned())),
            None => Ok(()),
        }
    }

    /// Fail if a pattern matched none of the paths, unless it names the root.
    pub(crate) fn check_matched(&self) -> Result<(), Error> {
        let unmatched = self
            .patterns
            .named()
            .find(|(index, named)| !self.seen[*index] && !named.path.is_empty());
        match unmatched {
            Some((_, named)) => Err(Error::Unmatched(named.given.to_owned())),
            None => Ok(()),
        }
    }
}

/// What a pattern says about paths without matching them.
#[derive(Clone, Copy)]
pub(super) struct Named<'a> {
    /// The pattern as it was given.
    pub(super) given: &'a BStr,
    /// The path without magic, empty for the root.
    pub(super) path: &'a BStr,
    /// The path up to the first wildcard.
    pub(super) literal: &'a BStr,
    /// The names in `literal` that are whole, without a `/` at the end.
    pub(super) whole: &'a BStr,
    pub(super) icase: bool,
    /// Whether the pattern is a path, without wildcards and without `glob` or `icase`.
    pub(super) is_plain: bool,
}

impl Named<'_> {
    /// The path without a `/` at its end.
    pub(super) fn entry(&self) -> &BStr {
        trimmed(self.path)
    }

    /// Whether the pattern names `path` or something below it (git's
    /// `exclude_matches_pathspec()`).
    pub(super) fn names(&self, path: &BStr) -> bool {
        let equal = |name: &[u8]| {
            if self.icase {
                name.eq_ignore_ascii_case(path)
            } else {
                name == path.as_bytes()
            }
        };
        match self.literal.get(path.len()) {
            None => self.literal.len() == path.len() && equal(self.literal),
            Some(b'/') => equal(&self.literal[..path.len()]),
            Some(_) => false,
        }
    }
}

impl Pattern {
    fn everything() -> Pattern {
        Pattern {
            given: ".".into(),
            path: BString::default(),
            literal: 0,
            exclude: false,
            glob: false,
            icase: false,
            fold: false,
        }
    }

    /// Read `given` as git's `init_pathspec_item()` does. `backslash` is whether `\` separates
    /// names too, as on Windows.
    fn new(given: &BStr, backslash: bool) -> Result<Pattern, Error> {
        let invalid = |reason: String| Error::InvalidPattern {
            pattern: given.to_owned(),
            source: reason.into(),
        };
        if given.is_empty() {
            return Err(invalid("a pattern must not be empty".into()));
        }
        if given.contains(&0) {
            return Err(invalid("a pattern must not contain NUL".into()));
        }
        let mut out = Pattern {
            given: given.to_owned(),
            ..Pattern::everything()
        };
        let mut top = false;
        let mut literal = false;
        let path = if let Some(magic) = given.strip_prefix(b":(") {
            let mut rest = magic;
            loop {
                let end = end_of_word(rest);
                let word = &rest[..end];
                match word {
                    b"" => {}
                    b"top" => top = true,
                    b"literal" => literal = true,
                    b"glob" => out.glob = true,
                    b"icase" => out.icase = true,
                    b"exclude" => out.exclude = true,
                    b"attr" => return Err(unsupported_attributes(given)),
                    word if word.starts_with(b"attr:") => {
                        return Err(unsupported_attributes(given));
                    }
                    word => {
                        return Err(invalid(format!("unknown magic '{}'", word.as_bstr())));
                    }
                }
                match rest.get(end) {
                    Some(b')') => break &rest[end + 1..],
                    Some(_) => rest = &rest[end + 1..],
                    None => return Err(invalid("the magic does not end with ')'".into())),
                }
            }
        } else if let Some(magic) = given.strip_prefix(b":") {
            let mut end = 0;
            while let Some(byte) = magic.get(end) {
                match byte {
                    b'/' => top = true,
                    b'!' | b'^' => out.exclude = true,
                    b':' => break,
                    // git keeps these for magic to come.
                    b'"' | b'#' | b'%' | b'&' | b'\'' | b',' | b'-' | b';' | b'<' | b'=' | b'>'
                    | b'@' | b'_' | b'`' | b'~' => {
                        return Err(invalid(format!("unknown magic '{}'", char::from(*byte))));
                    }
                    _ => break,
                }
                end += 1;
            }
            let rest = &magic[end..];
            rest.strip_prefix(b":").unwrap_or(rest)
        } else {
            given.as_bytes()
        };
        if literal && out.glob {
            return Err(invalid("'literal' and 'glob' exclude each other".into()));
        }

        let is_separator = |byte: &u8| *byte == b'/' || (backslash && *byte == b'\\');
        let is_absolute = |path: &[u8]| {
            let has_drive = backslash
                && path.first().is_some_and(u8::is_ascii_alphabetic)
                && path.get(1) == Some(&b':');
            has_drive || path.first().is_some_and(is_separator)
        };
        let absolute = || invalid("a pattern is relative to the root of the worktree".into());
        if is_absolute(path) {
            return Err(absolute());
        }
        let outside = || invalid("the pattern leads out of the worktree".into());
        out.path = if top {
            // git takes the path as it is, so `..` would not match anything.
            if path.split(is_separator).any(|name| name == b"..") {
                return Err(outside());
            }
            path.into()
        } else {
            normalize(path, is_separator).ok_or_else(outside)?.into()
        };
        // `./C:/x` has become `C:/x`.
        if is_absolute(&out.path) {
            return Err(absolute());
        }
        // `find_wildcard()` looks for one if there may be one.
        out.literal = if literal { usize::MAX } else { 0 };
        out.find_wildcard();
        Ok(out)
    }

    /// Set `literal`, which is `usize::MAX` if wildcards are not special.
    fn find_wildcard(&mut self) {
        if self.literal == usize::MAX {
            return;
        }
        self.literal = self.path.find_byteset(b"*?[\\").unwrap_or(self.path.len());
    }

    fn equal(&self, one: &[u8], other: &[u8]) -> bool {
        if self.fold {
            one.eq_ignore_ascii_case(other)
        } else {
            one == other
        }
    }

    /// git's `match_pathspec_item()`.
    fn matches(&self, name: &BStr, is_dir: bool) -> bool {
        if self.matches_literally(name, is_dir) {
            return true;
        }
        let literal = self.literal_len();
        if literal == self.path.len()
            || name.len() < literal
            || !self.equal(&self.path[..literal], &name[..literal])
        {
            return false;
        }
        let mut mode = wildmatch::Mode::empty();
        mode.set(wildmatch::Mode::NO_MATCH_SLASH_LITERAL, self.glob);
        mode.set(wildmatch::Mode::IGNORE_CASE, self.fold);
        // What `**` means depends on what is before it, and git passes on the rest only.
        gix::glob::wildmatch(
            self.path[literal..].as_bstr(),
            name[literal..].as_bstr(),
            mode,
        )
    }

    /// Whether the pattern is `name` or a directory above it.
    fn matches_literally(&self, name: &BStr, is_dir: bool) -> bool {
        let path = &self.path;
        if path.is_empty() {
            return true;
        }
        match name.get(..path.len()) {
            Some(start) => {
                self.equal(start, path)
                    && (name.len() == path.len()
                        || path.ends_with(b"/")
                        || name[path.len()] == b'/')
            }
            None => {
                is_dir
                    && path.len() == name.len() + 1
                    && path.ends_with(b"/")
                    && self.equal(&path[..name.len()], name)
            }
        }
    }

    fn reaches_below(&self, dir: &BStr) -> bool {
        if dir.is_empty() || self.matches_literally(dir, true) {
            return true;
        }
        let mut dir = dir.to_owned();
        dir.push(b'/');
        let literal = self.literal_len();
        let common = literal.min(dir.len());
        // A path without wildcards has to go on below the directory.
        self.equal(&self.path[..common], &dir[..common])
            && (dir.len() < self.path.len() || literal < self.path.len())
    }

    fn literal_len(&self) -> usize {
        self.literal.min(self.path.len())
    }
}

fn unsupported_attributes(given: &BStr) -> Error {
    Error::Unsupported(format!("the pattern '{given}', which goes by attributes"))
}

/// Where the first word of magic ends: at a `,` or `)` that is not escaped, or the end.
fn end_of_word(magic: &[u8]) -> usize {
    let mut at = 0;
    while let Some(byte) = magic.get(at) {
        match byte {
            b'\\' if at + 1 < magic.len() => at += 2,
            b',' | b')' => return at,
            _ => at += 1,
        }
    }
    magic.len()
}

/// `path` without empty names, `.` and `..`, or `None` if it leads out of its root (git's
/// `normalize_path_copy()`). What was a directory by its form ends with `/`.
fn normalize(path: &[u8], is_separator: impl Fn(&u8) -> bool) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(path.len());
    let mut names = path.split(is_separator).peekable();
    while let Some(name) = names.next() {
        match name {
            b"" | b"." => {}
            b".." => {
                out.pop()?;
                out.truncate(out.rfind_byte(b'/').map_or(0, |slash| slash + 1));
            }
            name => {
                out.extend_from_slice(name);
                if names.peek().is_some() {
                    out.push(b'/');
                }
            }
        }
    }
    Some(out)
}

fn trimmed(path: &BStr) -> &BStr {
    path.strip_suffix(b"/").unwrap_or(path).as_bstr()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(given: &str) -> Pattern {
        Pattern::new(given.into(), false).unwrap_or_else(|err| panic!("{given}: {err:?}"))
    }

    fn patterns(given: &[&str], ignore_case: bool) -> Patterns {
        let given: Vec<BString> = given.iter().map(|given| (*given).into()).collect();
        Patterns::new(&given, ignore_case, ToOwned::to_owned).expect("valid patterns")
    }

    #[test]
    fn paths_are_normalized() {
        for (given, path) in [
            (".", ""),
            ("./", ""),
            (":", ""),
            (":/", ""),
            (":(top)", ""),
            ("a//b", "a/b"),
            ("./a", "a"),
            ("a/.", "a/"),
            ("a/b/..", "a/"),
            ("a/b/../c", "a/c"),
            ("a/../b", "b"),
            ("d/", "d/"),
            ("d//", "d/"),
            (":/(a)/x", "(a)/x"),
            (":!(a)/x", "(a)/x"),
            ("::x", "x"),
            (":(top)a//b", "a//b"),
            ("..a", "..a"),
        ] {
            assert_eq!(read(given).path, path, "{given}");
        }
    }

    #[test]
    fn magic_is_read_as_git_reads_it() {
        assert!(read(":!a").exclude);
        assert!(read(":^a").exclude);
        assert!(read(":!/a").exclude);
        assert!(read(":(exclude,icase)a").icase);
        assert!(read(":(,glob,)a").glob);
        assert_eq!(read(":(literal)a*").literal_len(), 2);
        assert_eq!(read("a*").literal_len(), 1);
    }

    #[test]
    fn invalid_patterns_are_refused() {
        for given in [
            "",
            "/",
            ":!/../x",
            ":(top)/x",
            "/a",
            "..",
            "a/../../b",
            ":(unknown)a",
            ":(top",
            ":(literal,glob)a",
            ":%a",
            "a\0b",
            ":(prefix:1)a",
        ] {
            let err = Pattern::new(given.into(), false).expect_err(given);
            assert!(
                matches!(err, Error::InvalidPattern { .. }),
                "{given}: {err:?}"
            );
        }
        for given in [r"C:\a", r"\a", "c:a", r"a\..\..\b", "./C:/a", "a/../C:/b"] {
            assert!(Pattern::new(given.into(), true).is_err(), "{given}");
        }
        assert_eq!(
            Pattern::new(r"a\b".into(), true).expect("valid").path,
            "a/b"
        );
        assert!(matches!(
            Pattern::new(":(attr:x)a".into(), false),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn names_are_matched_as_git_matches_them() {
        for (given, name, is_dir, expected) in [
            (".", "a/b", false, true),
            ("d", "d", false, true),
            ("d", "d/x", false, true),
            ("d/", "d/x", false, true),
            ("d/", "d", false, false),
            ("d/", "d", true, true),
            ("d", "dx", false, false),
            ("D", "d", false, false),
            (":(icase)D/X", "d/x", false, true),
            ("*.c", "d/x.c", false, true),
            (":(glob)*.c", "d/x.c", false, false),
            (":(glob)**/*.c", "d/x.c", false, true),
            (":(glob)**/*.c", "x.c", false, true),
            // What git passes on starts with `**`.
            (":(glob)d**/x", "d/a/x", false, true),
            ("x[1]", "x1", false, true),
            ("x[1]", "x[1]", false, true),
            (":(literal)x[1]", "x1", false, false),
            ("sub/*", "sub/", false, true),
            ("sub/x", "sub/", false, false),
        ] {
            assert_eq!(
                patterns(&[given], false).select(name.into(), is_dir),
                expected,
                "{given} {name}"
            );
        }
    }

    #[test]
    fn excluded_names_are_not_selected() {
        let all_but = patterns(&[":!d", ":!*.o"], false);
        assert!(all_but.select("a".into(), false));
        assert!(!all_but.select("d/x".into(), false));
        assert!(!all_but.select("a.o".into(), false));
        assert!(all_but.select("D/x".into(), false));
        assert!(!patterns(&[":!d"], true).select("D/x".into(), false));

        assert!(all_but.exclude_below("d".into()));
        assert!(!all_but.exclude_below("e".into()));
        // `d/x` is not excluded by a wildcard that matches `d`.
        assert!(!patterns(&[":(exclude,glob)d*"], false).exclude_below("d".into()));
    }

    #[test]
    fn directories_are_entered_if_something_below_may_be_selected() {
        for (given, dir, expected) in [
            (".", "a", true),
            ("a", "a", true),
            ("a/", "a", true),
            ("a/b", "a", true),
            ("a/b", "a/b/c", true),
            ("a/b", "a/c", false),
            ("ab", "abc", false),
            ("ab", "a", false),
            ("ab*", "abc", true),
            ("ab*", "a", false),
            ("a/*.c", "a", true),
            ("a/*.c", "a/b", true),
            ("a/*.c", "b", false),
            (":(icase)A/b", "a", true),
        ] {
            assert_eq!(
                patterns(&[given], false).reach_below(dir.into()),
                expected,
                "{given} {dir}"
            );
        }
    }

    #[test]
    fn a_pattern_names_paths_up_to_its_wildcard() {
        let names = |given: &str, path: &str| {
            let patterns = patterns(&[given], false);
            let (_, named) = patterns.named().next().expect("a pattern");
            named.names(path.into())
        };
        assert!(names("out/a", "out"));
        assert!(names("out/", "out"));
        assert!(names("out/*", "out"));
        assert!(names("a.o", "a.o"));
        assert!(names(":(literal)a*", "a*"));
        assert!(!names("a.*", "a.o"));
        assert!(!names("a", "a.o"));
        assert!(!names(".", "a"));
    }
}

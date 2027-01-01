//! Reading configuration values as git reads them, where gix reads them in another way.

use std::ffi::OsString;
use std::path::PathBuf;

use gix::bstr::{BStr, BString, ByteSlice};
use gix::config::file::SectionRef;

/// One line of a section: a key, in lower case, and its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) key: String,
    /// `None` for a key without a value (no `=`), which git reads as true where it expects a
    /// boolean, and fails on elsewhere.
    pub(crate) value: Option<BString>,
}

/// The keys and values of `section`, in order.
///
/// gix reads a key without a value like one with an empty value, so the text of the section is
/// parsed again to tell them apart.
pub(crate) fn entries(section: &SectionRef<'_>) -> Result<Vec<Entry>, String> {
    use gix::config::parse::{EventRef, Events};

    let text = section.to_bstring();
    let events = Events::from_bytes(&text, None)
        .map_err(|_| "a section of the configuration that cannot be read".to_owned())?;
    let mut keys: Vec<(String, bool)> = Vec::new();
    for event in events.sections().flat_map(|section| section.body()) {
        match event {
            EventRef::SectionValueName(name) => {
                keys.push((name.to_str_lossy().to_ascii_lowercase(), false));
            }
            EventRef::KeyValueSeparator => {
                if let Some((_, has_value)) = keys.last_mut() {
                    *has_value = true;
                }
            }
            _ => {}
        }
    }
    let mut entries: Vec<Entry> = Vec::with_capacity(keys.len());
    for (key, has_value) in keys {
        let value = if has_value {
            // `values()` has an entry for each occurrence of the key, also without a value.
            let occurrence = entries.iter().filter(|entry| entry.key == key).count();
            let value = section.values(&key).into_iter().nth(occurrence);
            Some(value.ok_or_else(|| format!("a value of {key} that cannot be read"))?)
        } else {
            None
        };
        entries.push(Entry { key, value });
    }
    Ok(entries)
}

/// The last entry of `key` (in lower case) in the sections `name` with `subsection`.
pub(crate) fn last_entry(
    config: &gix::config::File,
    name: &str,
    subsection: Option<&BStr>,
    key: &str,
) -> Result<Option<Entry>, String> {
    let mut last = None;
    for section in config.sections_by_name(name).into_iter().flatten() {
        if section.header().subsection_name() != subsection || !section.contains_value_name(key) {
            continue;
        }
        if let Some(entry) = entries(&section)?
            .into_iter()
            .rfind(|entry| entry.key == key)
        {
            last = Some(entry);
        }
    }
    Ok(last)
}

/// The path git reads from `path`, with `~/` and `~<user>/` expanded (`interpolate_path`), or
/// `None` where git cannot expand it and for an empty one. `%(prefix)/` is left to the caller, as
/// where git is installed is not known.
pub(crate) fn expand_path(path: &BStr) -> Option<PathBuf> {
    use gix::config::path::interpolate;

    // After `~` or `~user`, git appends the rest as it is, where gix would take what follows a
    // second slash for an absolute path.
    let mut path = path.to_owned();
    if path.starts_with(b"~")
        && let Some(slash) = path.find_byte(b'/')
    {
        while path.get(slash + 1) == Some(&b'/') {
            path.remove(slash + 1);
        }
    }
    gix::config::Path::from(std::borrow::Cow::Owned(path))
        .interpolate(interpolate::Context {
            home_dir: gix::path::env::home_dir().as_deref(),
            home_for_user: Some(interpolate::home_for_user),
            ..Default::default()
        })
        .ok()
}

/// The boolean git reads from `value`, as its `git_config_bool` does: true for a key without a
/// value, and otherwise from a word it knows, or a number (with an optional `k`, `m` or `g`) that
/// fits in an `int`. `None` for a value on which git fails.
pub(crate) fn git_bool(value: Option<&BStr>) -> Option<bool> {
    let Some(value) = value else {
        return Some(true);
    };
    // `git_parse_maybe_bool_text`, then a number as `git_parse_int` reads it.
    let word = value.to_ascii_lowercase();
    match word.as_slice() {
        b"" | b"false" | b"no" | b"off" => Some(false),
        b"true" | b"yes" | b"on" => Some(true),
        _ => git_signed(Some(value), i64::from(i32::MAX)).map(|number| number != 0),
    }
}

/// The number git reads from `value` with `git_parse_signed`, if it is at most `max` either way:
/// what C's `strtoimax` reads in base 0 (decimal, `0x` hexadecimal or `0` octal, after spaces and
/// a sign), times the unit `k`, `m` or `g` (any case) that may follow. `None` where git fails.
pub(crate) fn git_signed(value: Option<&BStr>, max: i64) -> Option<i64> {
    let value = value?;
    let text = value.as_bytes();
    let mut i = text
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r'))
        .unwrap_or(text.len());
    let negative = match text.get(i) {
        Some(b'-') => {
            i += 1;
            true
        }
        Some(b'+') => {
            i += 1;
            false
        }
        _ => false,
    };
    let (radix, start) = match &text[i..] {
        [b'0', b'x' | b'X', next, ..] if next.is_ascii_hexdigit() => (16, i + 2),
        [b'0', ..] => (8, i),
        _ => (10, i),
    };
    let digits = text[start..]
        .iter()
        .take_while(|b| (**b as char).is_digit(radix))
        .count();
    if digits == 0 {
        return None;
    }
    let end = start + digits;
    let magnitude = std::str::from_utf8(&text[start..end]).ok()?;
    // `strtoimax` fails with ERANGE outside of `intmax_t`.
    let magnitude = i128::from_str_radix(magnitude, radix).ok()?;
    let number = if negative { -magnitude } else { magnitude };
    let number = i64::try_from(number).ok()?;
    let factor: i64 = match text[end..].to_ascii_lowercase().as_slice() {
        b"" => 1,
        b"k" => 1 << 10,
        b"m" => 1 << 20,
        b"g" => 1 << 30,
        _ => return None,
    };
    if (number < 0 && (-max - 1) / factor > number) || (number > 0 && max / factor < number) {
        return None;
    }
    Some(number * factor)
}

/// The boolean `<name>.<subsection>.<key>` (`key` in lower case), if it is set. The error names a
/// value on which git fails.
pub(crate) fn boolean(
    config: &gix::config::File,
    name: &str,
    subsection: Option<&BStr>,
    key: &str,
) -> Result<Option<bool>, String> {
    let Some(entry) = last_entry(config, name, subsection, key)? else {
        return Ok(None);
    };
    git_bool(entry.value.as_ref().map(|value| value.as_bstr()))
        .map(Some)
        .ok_or_else(|| format!("a value of {name}.{key} that git does not read"))
}

/// Refuse a repository whose refs or objects are stored in another way than git's usual files. gix
/// opens it, but reads none of them and writes files that git does not read.
pub(crate) fn check_storage(config: &gix::config::File) -> Result<(), String> {
    check_storage_with(config, |name| std::env::var_os(name))
}

fn check_storage_with(
    config: &gix::config::File,
    variable: impl Fn(&str) -> Option<OsString>,
) -> Result<(), String> {
    if let Some(entry) = last_entry(config, "extensions", None, "refstorage")?
        && entry.value.is_none_or(|value| value != "files")
    {
        return Err("refs stored in another format than files (extensions.refStorage)".into());
    }
    // The second is the older name, which git reads without the first.
    for name in ["GIT_REF_STORAGE_FORMAT", "GIT_REFERENCE_BACKEND"] {
        if let Some(value) = variable(name) {
            if value != "files" {
                return Err(format!("refs stored in another format than files ({name})"));
            }
            break;
        }
    }
    if let Some(entry) = last_entry(config, "extensions", None, "objectstorage")?
        && entry.value.is_none_or(|value| value != "files")
    {
        return Err(
            "objects stored in another format than files (extensions.objectStorage)".into(),
        );
    }
    if variable("GIT_OBJECT_STORAGE_FORMAT").is_some_and(|value| value != "files") {
        return Err(
            "objects stored in another format than files (GIT_OBJECT_STORAGE_FORMAT)".into(),
        );
    }
    Ok(())
}

/// Refuse a `core.sharedRepository` that gives files other permissions than the umask.
pub(crate) fn check_shared_repository(config: &gix::config::Snapshot<'_>) -> Result<(), String> {
    // git reads the key without a value as `true`, which shares the repository with the group.
    let value = config.string("core.sharedRepository");
    if value.is_none() && config.boolean("core.sharedRepository") == Some(true) {
        return Err("core.sharedRepository without a value".into());
    }
    if let Some(value) = value {
        let permissions = gix::config::tree::Core::SHARED_REPOSITORY
            .try_into_shared_repository(Some(value.as_bstr()));
        // The default policy, `umask`, is the default value of the type.
        if !permissions.is_ok_and(|permissions| permissions == Default::default()) {
            return Err(format!("core.sharedRepository={value}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_read_as_git_reads_them() {
        let int = i64::from(i32::MAX);
        for (value, expected) in [
            (Some("12"), Some(12)),
            (Some(" -12"), Some(-12)),
            (Some("+7"), Some(7)),
            (Some("0x10"), Some(16)),
            (Some("010"), Some(8)),
            (Some("0"), Some(0)),
            (Some("09"), None),
            (Some("2k"), Some(2048)),
            (Some("1G"), Some(1 << 30)),
            (Some("2g"), None),
            (Some("-2g"), Some(-(1 << 31))),
            (Some("2147483647"), Some(int)),
            (Some("2147483648"), None),
            (Some("1kb"), None),
            (Some("1 "), None),
            (Some(""), None),
            (Some("x"), None),
            (Some("99999999999999999999"), None),
            (None, None),
        ] {
            assert_eq!(
                git_signed(value.map(Into::into), int),
                expected,
                "{value:?}"
            );
        }
    }

    fn parse(text: &str) -> gix::config::File {
        gix::config::File::try_from(text).expect("valid configuration")
    }

    #[test]
    fn only_refs_and_objects_in_files_are_read() {
        type Variables = &'static [(&'static str, &'static str)];
        let check = |text: &str, variables: Variables| {
            check_storage_with(&parse(text), |name| {
                variables
                    .iter()
                    .find(|(other, _)| *other == name)
                    .map(|(_, value)| value.into())
            })
        };
        let cases: [(&str, Variables); 5] = [
            ("", &[]),
            (
                "[extensions]\nrefStorage = files\nobjectStorage = files",
                &[],
            ),
            ("", &[("GIT_REF_STORAGE_FORMAT", "files")]),
            // The older name does not count next to the newer one.
            (
                "",
                &[
                    ("GIT_REF_STORAGE_FORMAT", "files"),
                    ("GIT_REFERENCE_BACKEND", "reftable"),
                ],
            ),
            ("", &[("GIT_OBJECT_STORAGE_FORMAT", "files")]),
        ];
        for (text, variables) in cases {
            assert_eq!(check(text, variables), Ok(()), "{text} {variables:?}");
        }
        let cases: [(&str, Variables); 7] = [
            ("[extensions]\nrefStorage = reftable", &[]),
            ("[extensions]\nobjectStorage = other", &[]),
            ("[extensions]\nobjectStorage = files://elsewhere", &[]),
            ("[extensions]\nobjectStorage", &[]),
            ("", &[("GIT_REF_STORAGE_FORMAT", "reftable")]),
            ("", &[("GIT_REFERENCE_BACKEND", "reftable")]),
            ("", &[("GIT_OBJECT_STORAGE_FORMAT", "other")]),
        ];
        for (text, variables) in cases {
            assert!(check(text, variables).is_err(), "{text} {variables:?}");
        }
    }

    #[test]
    fn keys_without_a_value_are_told_apart_from_empty_values() {
        let config = parse(
            "[remote \"o\"]\n\turl\n\tURL =\n\turl = a # comment\n\tpush\n\
             \turl = \"b;\" c\\\n d\n\tprune",
        );
        let section = config.sections().next().expect("one section");
        let entries: Vec<(String, Option<String>)> = entries(&section)
            .expect("readable")
            .into_iter()
            .map(|entry| (entry.key, entry.value.map(|value| value.to_string())))
            .collect();
        let entry = |key: &str, value: Option<&str>| (key.to_owned(), value.map(str::to_owned));
        assert_eq!(
            entries,
            [
                entry("url", None),
                entry("url", Some("")),
                entry("url", Some("a")),
                entry("push", None),
                entry("url", Some("b; c d")),
                entry("prune", None),
            ]
        );
    }

    #[test]
    fn the_last_entry_counts() {
        let config = parse(
            "[http]\n\tv = 1\n[http \"u\"]\n\tv = 2\n[HTTP]\n\tV = 3\n\tother = 4\n[http]\n\tother",
        );
        let last = |subsection: Option<&str>, key| {
            last_entry(&config, "http", subsection.map(|name| name.into()), key)
                .expect("readable")
                .map(|entry| entry.value.map(|value| value.to_string()))
        };
        assert_eq!(last(None, "v"), Some(Some("3".into())));
        assert_eq!(last(Some("u"), "v"), Some(Some("2".into())));
        assert_eq!(last(None, "other"), Some(None));
        assert_eq!(last(None, "missing"), None);
    }

    #[test]
    fn booleans_are_read_as_git_reads_them() {
        for (value, expected) in [
            ("", Some(false)),
            ("true", Some(true)),
            ("YES", Some(true)),
            ("on", Some(true)),
            ("off", Some(false)),
            ("No", Some(false)),
            ("0", Some(false)),
            ("2", Some(true)),
            ("-1", Some(true)),
            ("1k", Some(true)),
            ("4g", None),
            ("maybe", None),
            ("0x0", Some(false)),
            (" 1", Some(true)),
            ("0b1", None),
            ("true ", None),
        ] {
            assert_eq!(git_bool(Some(value.into())), expected, "{value:?}");
        }
        assert_eq!(git_bool(None), Some(true));
    }
}

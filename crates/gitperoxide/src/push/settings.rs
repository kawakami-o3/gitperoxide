//! The `push.*` settings that change what is sent, read as git reads them.

use gix::bstr::{BString, ByteSlice};

use crate::git_config::{entries, git_bool};

/// When git signs a push, from `push.gpgSign`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Signing {
    #[default]
    Never,
    Always,
    /// Only if the remote asks for a signature by advertising `push-cert`.
    IfAsked,
}

/// The values of `push.<key>` (`key` in lower case), in the order git reads them.
fn values(config: &gix::config::File, key: &str) -> Result<Vec<Option<BString>>, String> {
    let mut values = Vec::new();
    for section in config.sections_by_name("push").into_iter().flatten() {
        if section.header().subsection_name().is_some() || !section.contains_value_name(key) {
            continue;
        }
        values.extend(
            entries(&section)?
                .into_iter()
                .filter(|entry| entry.key == key)
                .map(|entry| entry.value),
        );
    }
    Ok(values)
}

/// `push.gpgSign`. Like git, any value that is neither a boolean nor `if-asked` is an error, also
/// one that a later value overrides.
pub(super) fn signing(config: &gix::config::File) -> Result<Signing, String> {
    let mut signing = Signing::Never;
    for value in values(config, "gpgsign")? {
        signing = match git_bool(value.as_ref().map(|value| value.as_bstr())) {
            Some(true) => Signing::Always,
            Some(false) => Signing::Never,
            None if value
                .as_ref()
                .is_some_and(|value| value.eq_ignore_ascii_case(b"if-asked")) =>
            {
                Signing::IfAsked
            }
            None => return Err("a value of push.gpgSign that git does not read".into()),
        };
    }
    Ok(signing)
}

/// `push.pushOption`: each value adds an option, and an empty one removes those before it. A key
/// without a value is an error, as in git.
pub(super) fn push_options(config: &gix::config::File) -> Result<Vec<BString>, String> {
    let mut options = Vec::new();
    for value in values(config, "pushoption")? {
        let value = value.ok_or("push.pushOption without a value")?;
        if value.is_empty() {
            options.clear();
        } else {
            options.push(value);
        }
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> gix::config::File {
        gix::config::File::try_from(text).expect("valid configuration")
    }

    #[test]
    fn signing_reads_git_values_and_fails_on_others() {
        let cases = [
            ("", Ok(Signing::Never)),
            ("[push]\n\tgpgSign\n", Ok(Signing::Always)),
            ("[push]\n\tgpgSign = yes\n", Ok(Signing::Always)),
            ("[push]\n\tgpgSign = If-Asked\n", Ok(Signing::IfAsked)),
            (
                "[push]\n\tgpgSign = true\n[push]\n\tgpgSign = false\n",
                Ok(Signing::Never),
            ),
            ("[push \"x\"]\n\tgpgSign = true\n", Ok(Signing::Never)),
        ];
        for (text, expected) in cases {
            assert_eq!(signing(&parse(text)), expected, "{text}");
        }
        let bogus = "[push]\n\tgpgSign = bogus\n[push]\n\tgpgSign = false\n";
        assert!(signing(&parse(bogus)).is_err());
    }

    #[test]
    fn push_options_add_up_and_an_empty_value_clears_them() {
        let text = "[push]\n\tpushOption = a\n\tpushOption =\n\tpushOption = b\n[push]\n\
                    \tpushOption = c\n";
        assert_eq!(
            push_options(&parse(text)),
            Ok(vec![BString::from("b"), BString::from("c")])
        );
        assert!(push_options(&parse("[push]\n\tpushOption\n")).is_err());
    }
}

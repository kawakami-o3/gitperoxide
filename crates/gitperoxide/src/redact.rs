//! Keeping credentials in URLs out of errors.
//!
//! The errors of gix and reqwest have the URL of the request in them, and that of a redirect, which
//! may have a token as its query or user name.

use std::fmt;

use crate::ref_update::BoxError;

/// `err` as it is, unless it shows a URL with a user name, password or query. Then an error with
/// the same messages, without these, takes its place.
pub(crate) fn error(err: impl Into<BoxError>) -> BoxError {
    let err = err.into();
    let mut messages = vec![err.to_string()];
    let mut source = err.source();
    while let Some(err) = source {
        messages.push(err.to_string());
        source = err.source();
    }
    let debug = format!("{err:?}");
    if std::iter::once(&debug)
        .chain(&messages)
        .all(|text| without_secrets(text) == *text)
    {
        return err;
    }
    let mut redacted: Option<Box<Redacted>> = None;
    for message in messages.iter().rev() {
        redacted = Some(Box::new(Redacted {
            message: without_secrets(message),
            source: redacted,
        }));
    }
    redacted.expect("there is at least one message")
}

/// [`error()`] for an I/O error, of which the kind stays.
pub(crate) fn io(err: std::io::Error) -> std::io::Error {
    let kind = err.kind();
    match error(err).downcast::<std::io::Error>() {
        Ok(err) => *err,
        Err(redacted) => std::io::Error::new(kind, redacted),
    }
}

#[derive(Debug)]
struct Redacted {
    message: String,
    source: Option<Box<Redacted>>,
}

impl fmt::Display for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Redacted {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

/// The only query that gix adds itself.
const SERVICE: &str = "service=git-";

/// `text` with `…` for the user name, password, query and fragment of each URL in it.
fn without_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        out.push_str(before);
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | ')'))
            .unwrap_or(after.len());
        let (url, after) = after.split_at(end);
        let (path, query) = match url.find(['?', '#']) {
            Some(at) => (&url[..at], Some(&url[at..])),
            None => (url, None),
        };
        // A password may have a slash in it that should have been escaped.
        match path.rfind('@') {
            Some(at) => {
                out.push('…');
                out.push_str(&path[at..]);
            }
            None => out.push_str(path),
        }
        match query {
            Some(query) if query[1..].starts_with(SERVICE) && !query.contains('&') => {
                out.push_str(query);
            }
            Some(query) => {
                out.push_str(&query[..1]);
                out.push('…');
            }
            None => {}
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_lose_what_may_be_secret() {
        for (text, expected) in [
            ("no url", "no url"),
            ("at https://h/r.git: failed", "at https://h/r.git: failed"),
            (
                "(https://h/r/info/refs?service=git-upload-pack)",
                "(https://h/r/info/refs?service=git-upload-pack)",
            ),
            ("\"https://u:p@h/r\" x", "\"https://…@h/r\" x"),
            ("https://u:a/b@h/r", "https://…@h/r"),
            (
                "https://h/r?token=s/info/refs?service=git-x",
                "https://h/r?…",
            ),
            ("https://h/r?service=git-x&token=s", "https://h/r?…"),
            ("https://t@a http://h?x y", "https://…@a http://h?… y"),
        ] {
            assert_eq!(without_secrets(text), expected);
        }
    }

    #[test]
    fn errors_are_replaced_only_if_they_show_secrets() {
        let io = |text: &str| std::io::Error::other(text.to_owned());
        assert!(error(io("https://h/r")).is::<std::io::Error>());
        let shown = error(io("https://t@h/r"));
        assert!(!shown.is::<std::io::Error>());
        assert_eq!(shown.to_string(), "https://…@h/r");
        assert!(!format!("{shown:?}").contains("t@"));
        let kind = std::io::ErrorKind::TimedOut;
        let shown = super::io(std::io::Error::new(kind, "https://h/r?t"));
        assert_eq!(
            (shown.kind(), shown.to_string()),
            (kind, "https://h/r?…".into())
        );
    }
}

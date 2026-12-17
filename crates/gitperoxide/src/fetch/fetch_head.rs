//! `FETCH_HEAD`, which `git merge FETCH_HEAD` and `git pull` read.

use std::path::PathBuf;

use gix::bstr::{BStr, BString, ByteSlice, ByteVec};

/// The file of the worktree that is fetched in.
pub(super) fn path(repo: &gix::Repository) -> PathBuf {
    repo.git_dir().join("FETCH_HEAD")
}

/// One line of the file.
pub(super) struct Line<'a> {
    pub(super) id: gix::ObjectId,
    pub(super) merge: bool,
    /// The name of the remote's ref.
    pub(super) remote: &'a BStr,
}

/// The content for `lines`, with those to be merged first.
pub(super) fn content(lines: &[Line<'_>], url: &BStr) -> BString {
    let url = shown_url(url);
    let mut out = BString::default();
    for merge in [true, false] {
        for line in lines.iter().filter(|line| line.merge == merge) {
            out.push_str(line.id.to_string());
            out.push_str(if merge { "\t\t" } else { "\tnot-for-merge\t" });
            let (kind, name): (&str, &[u8]) = if line.remote == "HEAD" {
                ("", b"")
            } else if let Some(name) = line.remote.strip_prefix(b"refs/heads/") {
                ("branch ", name)
            } else if let Some(name) = line.remote.strip_prefix(b"refs/tags/") {
                ("tag ", name)
            } else if let Some(name) = line.remote.strip_prefix(b"refs/remotes/") {
                ("remote-tracking branch ", name)
            } else {
                ("", line.remote.as_bytes())
            };
            if !name.is_empty() {
                out.push_str(kind);
                out.push_str("'");
                out.push_str(name);
                out.push_str("' of ");
            }
            out.push_str(&url);
            out.push_str("\n");
        }
    }
    out
}

/// `url` without slashes at the end and `.git` before them, with line feeds written as `\n`.
fn shown_url(url: &BStr) -> BString {
    let end = url
        .iter()
        .rposition(|byte| *byte != b'/')
        .map_or(0, |at| at + 1);
    let url = &url[..end];
    let url = match url.strip_suffix(b".git") {
        // git keeps a URL that has hardly anything else.
        Some(rest) if rest.len() > 1 => rest,
        _ => url,
    };
    url.replace("\n", "\\n").into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_have_the_form_git_writes() {
        let id = gix::ObjectId::null(gix::hash::Kind::Sha1);
        let line = |remote: &'static str, merge| Line {
            id,
            merge,
            remote: remote.into(),
        };
        let lines = [
            line("refs/heads/a", false),
            line("refs/heads/b/c", true),
            line("refs/tags/v1", false),
            line("refs/remotes/o/x", false),
            line("refs/notes/n", false),
            line("HEAD", false),
        ];
        let expected = [
            "\t\tbranch 'b/c' of https://h/r",
            "\tnot-for-merge\tbranch 'a' of https://h/r",
            "\tnot-for-merge\ttag 'v1' of https://h/r",
            "\tnot-for-merge\tremote-tracking branch 'o/x' of https://h/r",
            "\tnot-for-merge\t'refs/notes/n' of https://h/r",
            "\tnot-for-merge\thttps://h/r",
        ]
        .map(|rest| format!("{id}{rest}\n"))
        .concat();
        assert_eq!(content(&lines, "https://h/r.git//".into()), expected);
    }

    #[test]
    fn urls_are_shortened() {
        for (url, shown) in [
            ("https://h/r", "https://h/r"),
            ("https://h/r.git", "https://h/r"),
            ("https://h/r.git/", "https://h/r"),
            ("https://h/r/.git", "https://h/r/"),
            ("https://h/a\nb", "https://h/a\\nb"),
        ] {
            assert_eq!(shown_url(url.into()), shown);
        }
    }
}

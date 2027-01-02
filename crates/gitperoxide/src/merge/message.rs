//! The message of a merge commit.

use gix::bstr::{BStr, BString, ByteSlice};

use super::settings::Cleanup;
use super::theirs::{Kind, Theirs};

/// The message that git makes for merging `theirs` into `branch`, the short name of the branch, or
/// `HEAD` if it is detached. `suppress_dest` are patterns of branches that it does not name.
pub(super) fn default(theirs: &Theirs, branch: &BStr, suppress_dest: &[BString]) -> BString {
    let mut message = BString::from(match theirs.kind {
        Kind::Branch => "Merge branch '",
        Kind::Tag => "Merge tag '",
        Kind::RemoteTrackingBranch => "Merge remote-tracking branch '",
        Kind::Commit => "Merge commit '",
    });
    message.extend_from_slice(&theirs.name);
    message.push(b'\'');
    let is_suppressed = suppress_dest.iter().any(|pattern| {
        gix::glob::wildmatch(
            pattern.as_bstr(),
            branch,
            gix::glob::wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
        )
    });
    if !is_suppressed {
        message.extend_from_slice(b" into ");
        message.extend_from_slice(branch);
    }
    message.push(b'\n');
    let body = theirs.tag.as_ref().map_or(&b""[..], |tag| tag.body());
    if !body.is_empty() {
        message.push(b'\n');
        message.extend_from_slice(body);
        if !body.ends_with(b"\n") {
            message.push(b'\n');
        }
    }
    // git removes one line end, which matters where the message is not cleaned up.
    message.pop();
    message
}

/// Clean up `message` as git does without an editor.
pub(super) fn clean_up(message: &BStr, cleanup: Cleanup) -> BString {
    if cleanup == Cleanup::Verbatim {
        return message.to_owned();
    }
    let mut cleaned = BString::default();
    let mut skipped = false;
    for line in message.split(|byte| *byte == b'\n') {
        let end = line
            .iter()
            .rposition(|byte| !matches!(byte, b' ' | b'\t' | b'\r'))
            .map_or(0, |last| last + 1);
        if end == 0 {
            skipped = true;
            continue;
        }
        if skipped && !cleaned.is_empty() {
            cleaned.push(b'\n');
        }
        skipped = false;
        cleaned.extend_from_slice(&line[..end]);
        cleaned.push(b'\n');
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitespace_is_cleaned_up_as_git_does() {
        for (message, expected) in [
            ("", ""),
            (" \n\t\n", ""),
            ("a", "a\n"),
            ("\n\na \t\r\n\n\n\nb\n\n", "a\n\nb\n"),
            ("# a\n b\n", "# a\n b\n"),
        ] {
            assert_eq!(clean_up(message.into(), Cleanup::Whitespace), expected);
            assert_eq!(clean_up(message.into(), Cleanup::Verbatim), message);
        }
    }

    #[test]
    fn suppressed_branches_are_not_named() {
        let theirs = Theirs {
            name: "side".into(),
            kind: Kind::Branch,
            commit: gix::ObjectId::null(gix::hash::Kind::Sha1),
            tag: None,
        };
        let into = |branch: &str, patterns: &[&str]| {
            let patterns: Vec<BString> = patterns.iter().map(|p| (*p).into()).collect();
            default(&theirs, branch.into(), &patterns).ends_with(branch.as_bytes())
        };
        assert!(!into("main", &["main", "master"]));
        assert!(into("mainly", &["main", "master"]));
        assert!(!into("release/1", &["release/*"]));
        assert!(into("release/1/a", &["release/*"]));
        assert!(!into("release/1/a", &["release/**"]));
        assert!(!into("HEAD", &["HEAD"]));
        assert!(into("main", &[]));
    }
}

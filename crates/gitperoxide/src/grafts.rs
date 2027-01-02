//! Grafts: a file that gives commits other parents, which git applies to history and gix does not.

use std::path::{Path, PathBuf};

use gix::bstr::ByteSlice;

/// Fail if the file that `GIT_GRAFT_FILE` names, or else that of `repo`, has a graft.
pub(crate) fn check(repo: &gix::Repository) -> Result<(), String> {
    match std::env::var_os("GIT_GRAFT_FILE") {
        Some(path) => check_file(&PathBuf::from(path), repo.object_hash()),
        None => check_own_file(repo),
    }
}

/// Fail if the file of `repo` has a graft, whatever the environment says, which git does not pass on
/// to another repository.
pub(crate) fn check_own_file(repo: &gix::Repository) -> Result<(), String> {
    check_file(
        &repo.common_dir().join("info").join("grafts"),
        repo.object_hash(),
    )
}

fn check_file(path: &Path, hash: gix::hash::Kind) -> Result<(), String> {
    let content = match std::fs::read(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("the file of grafts cannot be read: {err}")),
    };
    if content.lines().any(|line| is_graft(line, hash)) {
        return Err(
            "grafts (info/grafts or GIT_GRAFT_FILE), which git applies to history and gix does \
             not"
            .into(),
        );
    }
    Ok(())
}

/// git's `isspace()`.
fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// Whether git's `read_graft_line()` takes `line` for a graft: an object id and the ids of its
/// parents, each after one whitespace character.
fn is_graft(line: &[u8], hash: gix::hash::Kind) -> bool {
    let line = line.trim_end_with(|c| c.is_ascii() && is_space(c as u8));
    if line.is_empty() || line.starts_with(b"#") {
        return false;
    }
    let len = hash.len_in_hex();
    let is_id = |hex: &[u8]| hex.len() == len && hex.iter().all(u8::is_ascii_hexdigit);
    line.len() >= len
        && is_id(&line[..len])
        && (line.len() - len).is_multiple_of(len + 1)
        && line[len..]
            .chunks(len + 1)
            .all(|chunk| is_space(chunk[0]) && is_id(&chunk[1..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grafts_are_lines_git_reads() {
        let id = "1".repeat(40);
        let parent = "2".repeat(40);
        let sha1 = gix::hash::Kind::Sha1;
        assert!(is_graft(id.as_bytes(), sha1));
        assert!(is_graft(format!("{id} {parent}  \r").as_bytes(), sha1));
        assert!(is_graft(format!("{id}\t{parent}").as_bytes(), sha1));
        assert!(is_graft("A".repeat(40).as_bytes(), sha1));
        assert!(!is_graft("1".repeat(64).as_bytes(), sha1));
        assert!(!is_graft(b"   ", sha1));
        assert!(!is_graft(format!("#{id}").as_bytes(), sha1));
        assert!(!is_graft(format!("{id}  {parent}").as_bytes(), sha1));
        assert!(!is_graft(
            format!("{id} {}", "2".repeat(39)).as_bytes(),
            sha1
        ));
        assert!(!is_graft(b"not a graft", sha1));
    }
}

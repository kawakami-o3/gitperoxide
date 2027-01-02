//! Merge scenarios: a history made once, merged by git in one copy of the repository and by
//! gitperoxide in another.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Output;
use std::sync::atomic::AtomicBool;

use gitperoxide::gix;
use gitperoxide::merge::{self, Error, Outcome};

use crate::driver::open;
use crate::fetch::Repo;
use crate::git::{self, EntryKind, Format, ReflogLine};
use crate::snapshot::{self, Snapshot};

/// What a commit has: kind, path and content.
pub type Entries<'a> = Vec<(EntryKind, &'a str, String)>;

/// A commit of a history: the branch that it is made on, the numbers of its parents among the
/// commits before it, and what it has.
pub type Commit<'a> = (&'a str, &'a [usize], Entries<'a>);

/// Files with their content.
pub fn files<'a>(files: &[(&'a str, &str)]) -> Entries<'a> {
    files
        .iter()
        .map(|(path, content)| (EntryKind::File, *path, (*content).to_owned()))
        .collect()
}

/// The lines `1` to `count`, of which those in `changed` are replaced.
pub fn numbers(count: usize, changed: &[(usize, &str)]) -> String {
    (1..=count)
        .map(|line| {
            let other = changed.iter().find(|(at, _)| *at == line);
            other.map_or_else(|| format!("line {line}\n"), |(_, text)| format!("{text}\n"))
        })
        .collect()
}

/// Make a repository with `commits`, and check out `main`.
pub fn build(path: &Path, format: Format, commits: &[Commit<'_>]) -> Repo {
    let repo = Repo::init(path, format, false);
    let mut stream = String::new();
    for (number, (branch, parents, entries)) in commits.iter().enumerate() {
        stream += &format!(
            "commit refs/heads/{branch}\nmark :{}\n\
             committer {} <{}> {} +0000\ndata {}\nc{number}\n",
            number + 1,
            git::NAME,
            git::EMAIL,
            1_600_000_000 + number,
            format!("c{number}").len(),
        );
        // Without a parent, git would take the commit that the branch has.
        for (at, parent) in parents.iter().enumerate() {
            let key = if at == 0 { "from" } else { "merge" };
            stream += &format!("{key} :{}\n", parent + 1);
        }
        stream += "deleteall\n";
        for (kind, path, content) in entries {
            let mode = match kind {
                EntryKind::File => "100644",
                EntryKind::Executable => "100755",
                EntryKind::Symlink => "120000",
                EntryKind::Submodule => {
                    stream += &format!("M 160000 {content} {path}\n");
                    continue;
                }
            };
            stream += &format!(
                "M {mode} inline {path}\ndata {}\n{content}\n",
                content.len()
            );
        }
        stream += "\n";
    }
    git::run_with(
        path,
        &["fast-import", "--quiet", "--force"],
        stream.as_bytes(),
        &[],
    );
    repo.git(&["reset", "--quiet", "--hard", "main"]);
    std::fs::remove_file(repo.git_dir.join("ORIG_HEAD")).expect("remove ORIG_HEAD");
    repo
}

/// Copy the repository `from`, which has no linked worktrees, to `to`.
pub fn copy(from: &Repo, to: &Path) -> Repo {
    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir(to).expect("create a directory");
        for entry in std::fs::read_dir(from).expect("readable directory") {
            let entry = entry.expect("readable entry");
            let kind = entry.file_type().expect("a file type");
            let to = to.join(entry.file_name());
            if kind.is_dir() {
                copy_dir(&entry.path(), &to);
            } else if kind.is_symlink() {
                let target = std::fs::read_link(entry.path()).expect("read the link");
                symlink(&target, &to);
            } else {
                std::fs::copy(entry.path(), to).expect("copy the file");
            }
        }
    }
    copy_dir(&from.path, to);
    Repo {
        path: to.to_owned(),
        git_dir: to.join(".git"),
    }
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).expect("create the link");
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) {
    std::os::windows::fs::symlink_file(target, link).expect("create the link");
}

/// Run `git merge --no-edit` with `args`.
pub fn git_merge(repo: &Path, args: &[&str]) -> Output {
    let mut all = vec!["-c", "maintenance.auto=false", "merge", "--no-edit"];
    all.extend(args);
    git::output(repo, &all)
}

/// Merge `theirs` with gitperoxide.
pub fn own_merge(
    repo: &Path,
    theirs: &str,
    configure: impl FnOnce(merge::Prepare<'_>) -> merge::Prepare<'_>,
) -> Result<Outcome, Error> {
    let repo = open(repo);
    configure(merge::prepare(&repo, theirs))
        .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
}

/// What a merge changes.
#[derive(Debug, PartialEq, Eq)]
pub struct State {
    pub snapshot: Snapshot,
    /// The lines of all reflogs, without identities and times.
    pub reflogs: Vec<ReflogLine>,
    pub orig_head: Option<String>,
    /// The names in the git directory, and in directories such as `sequencer`.
    pub files: Vec<String>,
}

impl State {
    pub fn take(repo: &Repo) -> State {
        let mut files = snapshot::git_dir(&repo.path).files;
        files.sort();
        State {
            snapshot: Snapshot::take(&repo.path),
            reflogs: git::reflogs(&repo.git_dir),
            orig_head: std::fs::read_to_string(repo.git_dir.join("ORIG_HEAD")).ok(),
            files,
        }
    }

    /// The state as text, without the id of the commit of `HEAD`, which has the time of the merge.
    pub fn without_id(&self, id: &str) -> String {
        format!("{self:#?}").replace(id, "<HEAD>")
    }
}

/// The commit of `HEAD`, without the times of the author and the committer, but with all line ends
/// of the message.
pub fn commit_without_times(repo: &Repo) -> String {
    let out = git::output(&repo.path, &["cat-file", "commit", "HEAD"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).expect("a commit in UTF-8");
    let (header, message) = text.split_once("\n\n").unwrap_or((&text, ""));
    let header: Vec<&str> = header
        .lines()
        .map(|line| {
            if line.starts_with("author ") || line.starts_with("committer ") {
                line.split_inclusive('>').next().expect("a part")
            } else {
                line
            }
        })
        .collect();
    format!("{}\n\n{message}", header.join("\n"))
}

/// The files of the object database.
pub fn object_files(repo: &Repo) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut pending = vec![repo.git_dir.join("objects")];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).expect("readable directory") {
            let path = entry.expect("readable entry").path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.insert(path.display().to_string());
            }
        }
    }
    found
}

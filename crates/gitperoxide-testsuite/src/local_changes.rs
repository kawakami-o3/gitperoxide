//! Checkout scenarios with local changes: the rows of the table of git 2.54's behaviour
//! (`tasks/2026-12-06-design/twoway-table.md`, ids like `1a` or `6s2`) and further scenarios of
//! blocked paths, unmerged paths, intent-to-add entries and assume-unchanged entries.
//!
//! Each scenario builds a repository whose `HEAD` is checked out and whose target commit, a child
//! of `HEAD`, is on no branch. The index and the worktree then get the scenario's local changes.
//! Building is deterministic, so that every implementation starts from the same state: after the
//! local changes, the index is refreshed with `git update-index --refresh`, except in scenarios
//! whose subject is the file metadata itself, which set modification times explicitly.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::git::{self, EntryKind, Format};

/// The content of a file in a scenario. All contents differ in size, except [`Content::Bx`],
/// which has the size of [`Content::A`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Content {
    /// `a\n`
    A,
    /// `bb\n`
    B,
    /// `ccc\n`
    C,
    /// `dddd\n`
    D,
    /// `b\n`, of the same size as [`Content::A`].
    Bx,
    /// Empty.
    Empty,
}

impl Content {
    /// The bytes of the content.
    pub fn as_str(self) -> &'static str {
        match self {
            Content::A => "a\n",
            Content::B => "bb\n",
            Content::C => "ccc\n",
            Content::D => "dddd\n",
            Content::Bx => "b\n",
            Content::Empty => "",
        }
    }

    fn parse(token: &str) -> Option<Content> {
        Some(match token {
            "-" => return None,
            "A" => Content::A,
            "B" => Content::B,
            "C" => Content::C,
            "D" => Content::D,
            "Bx" => Content::Bx,
            "E" => Content::Empty,
            other => panic!("unknown content {other:?}"),
        })
    }
}

/// The index entry of a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Staged {
    Absent,
    File(Content),
    IntentToAdd,
}

/// What the worktree has at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Present {
    Absent,
    File(Content),
    /// A directory with the file `inner`.
    Directory,
}

/// One path of a scenario.
#[derive(Debug, Clone)]
struct PathSpec {
    path: &'static str,
    head: Option<Content>,
    target: Option<Content>,
    index: Staged,
    worktree: Present,
}

impl PathSpec {
    /// Parse `"<path> <HEAD> <target> <index> <worktree>"`, where each state is a content
    /// (`A`, `B`, `C`, `D`, `Bx`, `E` for empty) or `-` for absent; the index may also be
    /// `ITA` (intent-to-add) and the worktree `DIR` (a directory).
    fn parse(spec: &'static str) -> PathSpec {
        let tokens: Vec<&'static str> = spec.split(' ').collect();
        let [path, head, target, index, worktree] = tokens[..] else {
            panic!("malformed path spec {spec:?}");
        };
        PathSpec {
            path,
            head: Content::parse(head),
            target: Content::parse(target),
            index: match index {
                "ITA" => Staged::IntentToAdd,
                other => Content::parse(other).map_or(Staged::Absent, Staged::File),
            },
            worktree: match worktree {
                "DIR" => Present::Directory,
                other => Content::parse(other).map_or(Present::Absent, Present::File),
            },
        }
    }
}

/// A function that changes a built repository further.
pub type Hook = fn(&Repo);

/// How a scenario is built.
#[derive(Debug, Clone)]
enum Kind {
    /// `HEAD` has the file `keep` (A) and the paths' `HEAD` contents; the target has `keep` and
    /// the paths' target contents.
    Paths(Vec<PathSpec>),
    /// A merge left `path` unmerged: the merge base has A, `HEAD` has C and the merged branch B,
    /// and the worktree has the conflict markers. `keep` and `others` have A everywhere. The
    /// target has `keep`, `others`, and `path` with `target`.
    Conflict {
        path: &'static str,
        others: &'static [&'static str],
        target: Option<Content>,
    },
}

/// A checkout scenario with local changes.
#[derive(Debug, Clone)]
pub struct Scenario {
    /// The id: the row of the table, or a name for the further scenarios.
    pub id: &'static str,
    kind: Kind,
    hook: Option<Hook>,
    refresh: bool,
}

impl Scenario {
    fn paths(id: &'static str, paths: &[&'static str]) -> Scenario {
        Scenario {
            id,
            kind: Kind::Paths(paths.iter().map(|spec| PathSpec::parse(spec)).collect()),
            hook: None,
            refresh: true,
        }
    }

    fn conflict(
        id: &'static str,
        path: &'static str,
        others: &'static [&'static str],
        target: Option<Content>,
    ) -> Scenario {
        Scenario {
            id,
            kind: Kind::Conflict {
                path,
                others,
                target,
            },
            hook: None,
            refresh: true,
        }
    }

    fn then(mut self, hook: Hook) -> Scenario {
        self.hook = Some(hook);
        self
    }

    /// Leave the index as the local changes left it, since the file metadata is the subject.
    fn without_refresh(mut self) -> Scenario {
        self.refresh = false;
        self
    }

    /// Build the scenario in a new temporary directory.
    pub fn build(&self, format: Format) -> Repo {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let path = dir.path().join("repo");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).expect("create the directory outside the worktree");
        git::init(&path, format, false);
        let mut repo = Repo {
            _dir: dir,
            path,
            outside,
            target_commit: String::new(),
            target_tree: String::new(),
        };
        match &self.kind {
            Kind::Paths(paths) => build_paths(&mut repo, paths),
            Kind::Conflict {
                path,
                others,
                target,
            } => build_conflict(&mut repo, path, others, *target),
        }
        if let Some(hook) = self.hook {
            hook(&repo);
        }
        if self.refresh {
            refresh(&repo);
        }
        repo
    }
}

/// A repository built for a [`Scenario`].
pub struct Repo {
    _dir: tempfile::TempDir,
    /// The worktree.
    pub path: PathBuf,
    /// A directory outside the worktree, next to it, which symbolic links in the worktree may
    /// point to as `../outside`.
    pub outside: PathBuf,
    /// The target commit.
    pub target_commit: String,
    /// The tree of the target commit.
    pub target_tree: String,
}

impl Repo {
    /// Run git in the worktree, panic unless it succeeds, and return its trimmed output.
    pub fn git(&self, args: &[&str]) -> String {
        git::run(&self.path, args)
    }

    /// The path of the index file.
    pub fn index_path(&self) -> PathBuf {
        self.path.join(".git").join("index")
    }

    /// Write `content` to `path` in the worktree, replacing files that are in the way of its
    /// parent directories.
    pub fn write(&self, path: &str, content: &str) {
        let file = self.path.join(path);
        let mut parent = PathBuf::new();
        for component in Path::new(path)
            .parent()
            .expect("a relative path")
            .components()
        {
            parent.push(component);
            let dir = self.path.join(&parent);
            if std::fs::symlink_metadata(&dir).is_ok_and(|metadata| !metadata.is_dir()) {
                std::fs::remove_file(&dir).expect("remove the file in the way");
            }
        }
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("create directories");
        std::fs::write(file, content).expect("write file");
    }

    /// Remove the file or symbolic link at `path` in the worktree, if there is one.
    pub fn remove_file(&self, path: &str) {
        let file = self.path.join(path);
        if std::fs::symlink_metadata(&file).is_ok_and(|metadata| !metadata.is_dir()) {
            std::fs::remove_file(file).expect("remove file");
        }
    }

    /// Replace whatever is at `path` in the worktree by a symbolic link to the directory outside
    /// the worktree.
    #[cfg(unix)]
    pub fn link_outside(&self, path: &str) {
        let link = self.path.join(path);
        match std::fs::symlink_metadata(&link) {
            Ok(metadata) if metadata.is_dir() => {
                std::fs::remove_dir_all(&link).expect("remove directory");
            }
            Ok(_) => std::fs::remove_file(&link).expect("remove file"),
            Err(_) => {}
        }
        let depth = Path::new(path).components().count();
        let target = format!("{}outside", "../".repeat(depth));
        std::os::unix::fs::symlink(target, link).expect("create symbolic link");
    }

    /// Append `pattern` to `.git/info/exclude`.
    pub fn exclude(&self, pattern: &str) {
        use std::io::Write;
        let path = self.path.join(".git/info/exclude");
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create directory");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open exclude file");
        writeln!(file, "{pattern}").expect("write exclude file");
    }
}

fn build_paths(repo: &mut Repo, paths: &[PathSpec]) {
    let keep = PathSpec::parse("keep A A A A");
    let paths: Vec<&PathSpec> = std::iter::once(&keep).chain(paths).collect();
    for spec in &paths {
        if let Some(content) = spec.head {
            repo.write(spec.path, content.as_str());
        }
    }
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "--quiet", "-m", "head"]);
    commit_target(
        repo,
        paths
            .iter()
            .filter_map(|spec| spec.target.map(|content| (spec.path, content)))
            .collect(),
    );

    // The index, changing only the paths whose entry differs from HEAD.
    for spec in &paths {
        let staged = match (spec.index, spec.head) {
            (Staged::Absent, None) => continue,
            (Staged::File(content), Some(head)) if content == head => continue,
            (staged, _) => staged,
        };
        match staged {
            Staged::Absent => {
                repo.git(&["rm", "--cached", "--quiet", "--", spec.path]);
            }
            Staged::File(content) => {
                repo.write(spec.path, content.as_str());
                repo.git(&["add", "--", spec.path]);
            }
            Staged::IntentToAdd => {
                if spec.head.is_some() {
                    repo.git(&["rm", "--cached", "--quiet", "--", spec.path]);
                }
                let Present::File(content) = spec.worktree else {
                    panic!("an intent-to-add entry needs a file in the worktree");
                };
                repo.write(spec.path, content.as_str());
                repo.git(&["add", "--intent-to-add", "--", spec.path]);
            }
        }
    }
    // The worktree, writing only the files whose content differs, so that the others keep their
    // file metadata.
    for spec in &paths {
        match spec.worktree {
            Present::Absent => repo.remove_file(spec.path),
            Present::Directory => {
                repo.remove_file(spec.path);
                repo.write(&format!("{}/inner", spec.path), Content::D.as_str());
            }
            Present::File(content) => {
                let current = std::fs::read(repo.path.join(spec.path)).ok();
                if current.as_deref() != Some(content.as_str().as_bytes()) {
                    repo.write(spec.path, content.as_str());
                }
            }
        }
    }
}

fn build_conflict(
    repo: &mut Repo,
    path: &'static str,
    others: &[&'static str],
    target: Option<Content>,
) {
    let unchanged = std::iter::once("keep").chain(others.iter().copied());
    for file in unchanged.clone().chain(std::iter::once(path)) {
        repo.write(file, Content::A.as_str());
    }
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "--quiet", "-m", "base"]);
    repo.git(&["branch", "side"]);
    repo.write(path, Content::C.as_str());
    repo.git(&["commit", "--quiet", "-a", "-m", "head"]);
    repo.git(&["checkout", "--quiet", "side"]);
    repo.write(path, Content::B.as_str());
    repo.git(&["commit", "--quiet", "-a", "-m", "side"]);
    repo.git(&["checkout", "--quiet", "main"]);
    let merge = git::output(&repo.path, &["merge", "--quiet", "side"]);
    assert!(!merge.status.success(), "the merge conflicts");
    let mut files: Vec<(&str, Content)> = unchanged.map(|file| (file, Content::A)).collect();
    files.extend(target.map(|content| (path, content)));
    commit_target(repo, files);
}

/// Commit the target files as a child of `HEAD`, without changing the index, the worktree or any
/// ref.
fn commit_target(repo: &mut Repo, files: Vec<(&str, Content)>) {
    let entries: Vec<(EntryKind, &str, &str)> = files
        .iter()
        .map(|(path, content)| (EntryKind::File, *path, content.as_str()))
        .collect();
    repo.target_tree = git::tree(&repo.path, &entries);
    let head = repo.git(&["rev-parse", "HEAD"]);
    repo.target_commit = git::commit_tree(&repo.path, &repo.target_tree, &[&head], "target");
}

/// Refresh the file metadata in the index. git exits with 1 when an entry needs updating or is
/// unmerged, but writes the index all the same.
fn refresh(repo: &Repo) {
    git::output(&repo.path, &["update-index", "-q", "--refresh"]);
}

/// A modification time long before any scenario is built.
fn past() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000)
}

/// A modification time after the scenario is built and checked out.
fn future() -> SystemTime {
    SystemTime::now() + Duration::from_secs(60)
}

fn set_mtime(path: &Path, time: SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(time))
        .expect("set the modification time");
}

/// Edit `f` from A to the same-size Bx in place, after the index recorded its metadata with an
/// old modification time, and restore that time. With `trust_ctime`, the status change time
/// shows the edit. With `racy`, the index gets the same modification time as the file, which
/// makes the entry racily clean.
fn edit_keeping_stat(repo: &Repo, trust_ctime: bool, racy: bool) {
    edit_keeping_stat_with(repo, trust_ctime, racy, |_| {});
}

/// Like [`edit_keeping_stat`], calling `before_edit` once the index records the file's metadata.
fn edit_keeping_stat_with(repo: &Repo, trust_ctime: bool, racy: bool, before_edit: fn(&Repo)) {
    use std::io::Write;

    if !trust_ctime {
        repo.git(&["config", "core.trustCTime", "false"]);
    }
    let file = repo.path.join("f");
    set_mtime(&file, past());
    refresh(repo);
    before_edit(repo);
    if trust_ctime {
        // The status change time is compared in whole seconds.
        std::thread::sleep(Duration::from_millis(1100));
    }
    std::fs::File::options()
        .write(true)
        .open(&file)
        .and_then(|mut file| file.write_all(Content::Bx.as_str().as_bytes()))
        .expect("write in place, keeping the size");
    set_mtime(&file, past());
    if racy {
        set_mtime(&repo.index_path(), past());
    }
}

/// Give `path` a newer modification time without changing its content.
fn touch(repo: &Repo, path: &str) {
    set_mtime(&repo.path.join(path), future());
}

/// Put a file into the directory outside the worktree and replace `d` by a symbolic link to it.
#[cfg(unix)]
fn link_d_outside_with_f(repo: &Repo) {
    std::fs::write(repo.outside.join("f"), "outside\n").expect("write outside");
    repo.link_outside("d");
}

/// All scenarios.
pub fn all() -> Vec<Scenario> {
    let s = Scenario::paths;
    #[allow(unused_mut)]
    let mut scenarios = vec![
        // 1. Worktree-only modification.
        s("1a", &["f A A A B"]),
        s("1b", &["f A C A B"]),
        s("1c", &["f A - A B"]),
        s("1d", &["f A C A C"]),
        // 2. Worktree deletion.
        s("2a", &["f A A A -"]),
        s("2b", &["f A C A -"]),
        s("2c", &["f A - A -"]),
        // 3. Staged changes, with the worktree as the index.
        s("3a", &["f A B B B"]),
        s("3b", &["f A A B B"]),
        s("3c", &["f A C B B"]),
        s("3d", &["f A A - -"]),
        s("3e", &["f A C - -"]),
        s("3f", &["f A - - -"]),
        s("3g", &["f - - B B"]),
        s("3h", &["f - B B B"]),
        s("3i", &["f - C B B"]),
        s("3j", &["f A A - A"]),
        s("3k", &["f A C - A"]),
        s("3l", &["f A - - A"]),
        // 4. Staged changes and a further change in the worktree.
        s("4a", &["f A B B D"]),
        s("4b", &["f A A B D"]),
        s("4c", &["f A C B D"]),
        s("4d", &["f A A B A"]),
        s("4e", &["f A B B -"]),
        s("4f", &["f A A B -"]),
        s("4g", &["f - - B D"]),
        s("4h", &["f - B B D"]),
        s("4i", &["f - C B D"]),
        s("4j", &["f - - B -"]),
        s("4k", &["f A - B B"]),
        s("4l", &["f A - B D"]),
        // 5. Intent-to-add.
        s("5a", &["f - - ITA B"]),
        s("5b", &["f - B ITA B"]),
        s("5c", &["f - C ITA B"]),
        // 6. Stat-only and racy changes.
        s("6a", &["f A C A A"])
            .then(|repo| {
                refresh(repo);
                repo.write("f", Content::Bx.as_str());
            })
            .without_refresh(),
        s("6b", &["f A C A A"])
            .then(|repo| edit_keeping_stat(repo, true, false))
            .without_refresh(),
        s("6c", &["f A C A A"])
            .then(|repo| edit_keeping_stat(repo, false, false))
            .without_refresh(),
        s("6d", &["f A - A A"])
            .then(|repo| edit_keeping_stat(repo, false, false))
            .without_refresh(),
        s("6e", &["f A A A A"])
            .then(|repo| edit_keeping_stat(repo, false, false))
            .without_refresh(),
        s("6f", &["f A C A A"])
            .then(|repo| edit_keeping_stat(repo, false, true))
            .without_refresh(),
        s("6g", &["f A - A A"])
            .then(|repo| edit_keeping_stat(repo, false, true))
            .without_refresh(),
        s("6h", &["f A A A A"])
            .then(|repo| edit_keeping_stat(repo, false, true))
            .without_refresh(),
        s("6s1", &["f A C A A"])
            .then(|repo| touch(repo, "f"))
            .without_refresh(),
        s("6s2", &["f A C A A"])
            .then(|repo| {
                touch(repo, "f");
                refresh(repo);
            })
            .without_refresh(),
        s("6s3", &["f A - A A"])
            .then(|repo| touch(repo, "f"))
            .without_refresh(),
        s("6s4", &["f A - A A"])
            .then(|repo| {
                touch(repo, "f");
                refresh(repo);
            })
            .without_refresh(),
        s("6s5", &["f A A A A"])
            .then(|repo| touch(repo, "f"))
            .without_refresh(),
        // 7. Untracked and ignored files in the way.
        s("7a", &["n - B - B"]),
        s("7b", &["n - B - C"]),
        s("7c", &["n - B - C"]).then(|repo| repo.exclude("n")),
        s("7d", &["n - B - DIR"]),
        s("7e", &["d/x A - A A"]).then(|repo| repo.write("d/u", Content::C.as_str())),
        s("7f", &["d/x A - A A"]).then(|repo| {
            repo.write("d/u", Content::C.as_str());
            repo.exclude("d/u");
        }),
        s("7g", &["n/y - B - -"]).then(|repo| repo.write("n/z", Content::C.as_str())),
        s("7h", &["n/y - B - -"]).then(|repo| repo.write("n", Content::C.as_str())),
        s("7i", &["n - B - DIR"]).then(|repo| repo.exclude("n/")),
        s("7j", &["d/x A - A A"]),
        // 8. Unmerged paths.
        Scenario::conflict("8a", "f", &[], Some(Content::C)),
        Scenario::conflict("8b", "f", &[], Some(Content::D)),
        Scenario::conflict("8c", "f", &[], None),
        Scenario::conflict("8d", "f", &["o"], Some(Content::C)),
        // 9. assume-unchanged.
        s("9a", &["f A A A B"]).then(assume_unchanged_f),
        s("9b", &["f A C A B"]).then(assume_unchanged_f),
        s("9c", &["f A - A B"]).then(assume_unchanged_f),
        // 10. Several offending paths.
        s(
            "10a",
            &[
                "a1 A C A B",
                "a2 A - A B",
                "b1 A C B B",
                "b2 A C B D",
                "c1 - B - C",
                "c2 - B - C",
                "z_ok A C A A",
            ],
        ),
        s(
            "10b",
            &["a_ok A C A A", "m A C B B", "z_ok - C - -", "z_del A - A A"],
        ),
        s("10c", &["p A C A B", "q A - A B", "r A C A -"]),
        s("10d", &["p - B - C", "q - B - C"]),
        s("10e", &["p A C B B", "q A - B B", "r - C B B"]),
        s("10f", &["a - B - C", "z A C A B"]),
        s("10g", &["a A C A B", "m A C B B", "z - B - C"]),
        s("10h", &["a A C B B", "m - B - C", "z A C A B"]),
        // 11. Paths only the index has.
        s("11a", &["s - - B B"]),
        s("11b", &["s - - B C"]),
        s("11c", &["s A - A A"]),
        // 12. The file metadata of kept entries.
        s("12a", &["k A A B B", "g A C A A", "t A A A A"])
            .then(|repo| touch(repo, "t"))
            .without_refresh(),
        // Changes between files and directories involving staged entries.
        s("staged_file_target_dir", &["s - - B B", "s/x - B - -"]),
        s("staged_dir_target_file", &["s - B - -", "s/x - - B B"]),
        s(
            "staged_dir_target_file_untracked",
            &["s - B - -", "s/x - - B B"],
        )
        .then(|repo| repo.write("s/u", Content::C.as_str())),
        s("staged_dir_head_file", &["s A A - -", "s/x - - B B"]),
        // Intent-to-add entries where a tree has the empty blob.
        s("intent_to_add_empty_target", &["n - E ITA B"]),
        s("intent_to_add_empty_target_head_file", &["g A E ITA C"]),
        s("intent_to_add_empty_head_target_changes", &["e E C ITA B"]),
        s("intent_to_add_empty_head_target_removes", &["e E - ITA B"]),
        s("intent_to_add_empty_head_and_target", &["e E E ITA B"]),
        s(
            "intent_to_add_empty_head_and_target_other_change",
            &["e E E ITA B", "g A C A A"],
        ),
        // An ignored file at a path whose deletion is staged, which the target also removes.
        s("ignored_3l", &["g A - - A"]).then(|repo| repo.exclude("g")),
        // assume-unchanged entries.
        s(
            "assume_unchanged_target_changes_other",
            &["d/f A A A A", "g A C A A"],
        )
        .then(|repo| {
            repo.git(&["update-index", "--assume-unchanged", "d/f", "g"]);
        }),
        s(
            "assume_unchanged_modified_target_same",
            &["d/f A A A B", "g A C A A"],
        )
        .then(|repo| {
            repo.git(&["update-index", "--assume-unchanged", "d/f"]);
        }),
        s("assume_unchanged_touched", &["g A C A A"]).then(|repo| {
            repo.git(&["update-index", "--assume-unchanged", "g"]);
            touch(repo, "g");
        }),
        // The order of refusals: `n.txt` sorts before `n/y`, whose parent `n` is in the way.
        s("order", &["n/y - B - -", "n.txt - B - C"])
            .then(|repo| repo.write("n", Content::C.as_str())),
        // Paths blocked by a file or a directory.
        s(
            "file_at_parent_target_changes",
            &["d/f A C A A", "g A A A A"],
        )
        .then(file_at_d),
        s(
            "file_at_parent_target_removes",
            &["d/f A - A A", "g A A A A"],
        )
        .then(file_at_d),
        s(
            "dir_at_file_target_changes",
            &["d/f A A A A", "g A C A DIR"],
        ),
        s(
            "dir_at_file_target_removes",
            &["d/f A A A A", "g A - A DIR"],
        ),
        s("dir_at_file_target_same", &["d/f A A A A", "g A A A DIR"]),
        Scenario::conflict(
            "unmerged_dir_target_changes",
            "d/f",
            &["f", "g"],
            Some(Content::D),
        )
        .then(dir_at_d_f),
        Scenario::conflict("unmerged_dir_target_removes", "d/f", &["f", "g"], None)
            .then(dir_at_d_f),
    ];
    scenarios.extend([
        // A racily changed file whose entry is kept and marked assume-unchanged.
        s("6h_assume_unchanged", &["f A A A A"])
            .then(|repo| edit_keeping_stat_with(repo, false, true, assume_unchanged_f))
            .without_refresh(),
        // One untracked file at the parent of two new paths.
        s("7h_two_paths", &["n/y - B - -", "n/z - C - -"])
            .then(|repo| repo.write("n", Content::C.as_str())),
    ]);
    #[cfg(unix)]
    scenarios.extend([
        // Paths blocked by a symbolic link to a directory outside the worktree.
        s("symlink_parent_target_same", &["d/f A A A A", "g A C A A"]).then(link_d_outside_with_f),
        s(
            "symlink_parent_target_changes",
            &["d/f A C A A", "g A A A A"],
        )
        .then(link_d_outside_with_f),
        s(
            "symlink_parent_target_removes",
            &["d/f A - A A", "g A A A A"],
        )
        .then(link_d_outside_with_f),
        s(
            "staged_deletion_symlink_parent_target_removes",
            &["d/f A - - -", "g A A A A"],
        )
        .then(link_d_outside_with_f),
        s(
            "staged_deletion_symlink_parent_target_same",
            &["d/f A A - -", "g A A A A"],
        )
        .then(link_d_outside_with_f),
        s(
            "staged_deletion_symlink_parent_target_changes",
            &["d/f A C - -", "g A A A A"],
        )
        .then(link_d_outside_with_f),
        Scenario::conflict(
            "unmerged_symlink_parent_target_changes",
            "d/f",
            &["f", "g"],
            Some(Content::D),
        )
        .then(link_d_outside_with_f),
        Scenario::conflict(
            "unmerged_symlink_parent_target_removes",
            "d/f",
            &["f", "g"],
            None,
        )
        .then(link_d_outside_with_f),
        // A tracked file replaced by a symbolic link.
        #[cfg(unix)]
        s("symlink_at_tracked_path_target_same", &["f A A A A"])
            .then(|repo| repo.link_outside("f")),
        #[cfg(unix)]
        s("symlink_at_tracked_path_target_changes", &["f A C A A"])
            .then(|repo| repo.link_outside("f")),
        // An untracked symbolic link at the parent of a new path.
        s("symlink_at_new_parent", &["n/y - B - -"]).then(|repo| repo.link_outside("n")),
        s("symlink_at_new_parent_with_file_outside", &["n/y - B - -"]).then(|repo| {
            std::fs::write(repo.outside.join("y"), "outside\n").expect("write outside");
            repo.link_outside("n");
        }),
    ]);
    scenarios
}

fn assume_unchanged_f(repo: &Repo) {
    repo.git(&["update-index", "--assume-unchanged", "f"]);
}

fn file_at_d(repo: &Repo) {
    std::fs::remove_dir_all(repo.path.join("d")).expect("remove directory");
    repo.write("d", "U\n");
}

fn dir_at_d_f(repo: &Repo) {
    repo.remove_file("d/f");
    repo.write("d/f/u", "u\n");
}

/// The scenario with `id`.
pub fn scenario(id: &str) -> Scenario {
    all()
        .into_iter()
        .find(|scenario| scenario.id == id)
        .unwrap_or_else(|| panic!("no scenario {id}"))
}

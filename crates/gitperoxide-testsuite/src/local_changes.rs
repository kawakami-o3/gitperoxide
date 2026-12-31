//! Checkout scenarios with local changes: the rows of the table of git 2.98's behaviour
//! (`tasks/2026-12-06-design/twoway-table.md`, ids like `1a` or `6s2`) and further scenarios of
//! blocked paths, unmerged paths, intent-to-add entries, assume-unchanged entries, executable
//! files and symbolic links.
//!
//! Each scenario builds a repository whose `HEAD` is checked out and whose target commit, a child
//! of `HEAD`, is on no branch. The index and the worktree then get the scenario's local changes.
//! Trees and index entries are made from blobs with the mode given, not from the worktree, so
//! that executable files and symbolic links are recorded as such whatever `core.fileMode` and
//! `core.symlinks` say. Building is deterministic, so that every implementation starts from the
//! same state: after the local changes, the index is refreshed with
//! `git update-index --refresh`, except in scenarios whose subject is the file metadata itself,
//! which set modification times explicitly.
//!
//! Scenarios with submodules (gitlinks) get a repository of their own outside the worktree, next to
//! the directory `outside`, which the gitlinks point into and the submodules in the worktree are
//! cloned from (`tasks/2026-12-06-design/checkout5-investigation.md`).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::git::{self, EntryKind, Format};

/// The content of a file in a scenario. The contents `A` to `D` differ in size, and [`Content::Bx`]
/// has the size of [`Content::A`]. The contents with line endings and `$Id$`
/// (`tasks/2026-12-06-design/checkout6-investigation.md`) and the `.gitattributes` contents are
/// blobs as they are, without conversion; a checkout may write them converted.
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
    /// `../outside\n`: as a symbolic link at the worktree root, it points to the directory
    /// outside the worktree.
    Outside,
    /// `../outside/f\n`: as a symbolic link at the worktree root, it points to the file `f` in
    /// the directory outside the worktree.
    OutsideFile,
    /// A `.gitmodules` file for the submodule `sub`, with the URL `../src`.
    Gitmodules,
    /// For a gitlink: the commit S1, S2 or S3 (1 to 3) of the submodule's repository.
    Commit(u8),
    /// `l1\nl2\n`
    Lines,
    /// `l1\r\nl2\r\n`: [`Content::Lines`] with CRLF.
    LinesCrlf,
    /// `l1\r\nl2\n`: mixed line endings.
    LinesMixed,
    /// `l1\nl2\r\n`: the other mixed line endings, of the size of [`Content::LinesMixed`].
    LinesMixed2,
    /// `a\r\n`: [`Content::A`] with CRLF.
    ACrlf,
    /// `$Id$\n`
    Id,
    /// `$Id: abc $\n`: an expanded `$Id$`.
    IdExpanded,
    /// `$Id: foo bar $\n`: an expanded `$Id$` with a space.
    IdExpandedSpace,
    /// `a\0\r\n`: binary content with CRLF.
    Nul,
    /// A `.gitattributes`: the lines of the token after `T:`, separated by `;`, with `,` for
    /// spaces, as `T:*,text,eol=crlf;k,-text`.
    Attributes(&'static str),
    /// A `.gitattributes` with `* text eol=crlf` and then a comment line of this length in bytes,
    /// without its line ending, which is CRLF if the flag is set: `W2047`, `W2048`, `W2048c`.
    LongLine(usize, bool),
    /// A `.gitattributes` with a NUL in a comment and then `* text eol=crlf`.
    AttributesNul,
    /// A `.gitattributes` with `* text eol=crlf` after a byte order mark.
    AttributesBom,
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
            Content::Outside => "../outside\n",
            Content::OutsideFile => "../outside/f\n",
            Content::Gitmodules => "[submodule \"sub\"]\n\tpath = sub\n\turl = ../src\n",
            Content::Commit(_) => panic!("a gitlink has no content"),
            Content::Lines => "l1\nl2\n",
            Content::LinesCrlf => "l1\r\nl2\r\n",
            Content::LinesMixed => "l1\r\nl2\n",
            Content::LinesMixed2 => "l1\nl2\r\n",
            Content::ACrlf => "a\r\n",
            Content::Id => "$Id$\n",
            Content::IdExpanded => "$Id: abc $\n",
            Content::IdExpandedSpace => "$Id: foo bar $\n",
            Content::Nul => "a\0\r\n",
            Content::Attributes(lines) => {
                let mut text = lines.replace(',', " ").replace(';', "\n");
                text.push('\n');
                leak(text)
            }
            Content::LongLine(len, crlf) => leak(format!(
                "* text eol=crlf\n#{}{}",
                "x".repeat(len - 1),
                if crlf { "\r\n" } else { "\n" }
            )),
            Content::AttributesNul => "#x\0\n* text eol=crlf\n",
            Content::AttributesBom => "\u{feff}* text eol=crlf\n",
        }
    }

    fn parse(token: &'static str) -> Content {
        if let Some(lines) = token.strip_prefix("T:") {
            return Content::Attributes(lines);
        }
        if let Some(len) = token.strip_prefix('W') {
            let (len, crlf) = match len.strip_suffix('c') {
                Some(len) => (len, true),
                None => (len, false),
            };
            return Content::LongLine(len.parse().expect("a line length"), crlf);
        }
        match token {
            "A" => Content::A,
            "B" => Content::B,
            "C" => Content::C,
            "D" => Content::D,
            "Bx" => Content::Bx,
            "E" => Content::Empty,
            "O" => Content::Outside,
            "Of" => Content::OutsideFile,
            "GM" => Content::Gitmodules,
            "L" => Content::Lines,
            "Lc" => Content::LinesCrlf,
            "Lm" => Content::LinesMixed,
            "Lm2" => Content::LinesMixed2,
            "Ac" => Content::ACrlf,
            "Id" => Content::Id,
            "Ide" => Content::IdExpanded,
            "Ids" => Content::IdExpandedSpace,
            "Nul" => Content::Nul,
            "Tnul" => Content::AttributesNul,
            "Tbom" => Content::AttributesBom,
            other => panic!("unknown content {other:?}"),
        }
    }
}

/// Keep `text` for the rest of the test run, for contents made from a token.
fn leak(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

/// What kind of file an [`Item`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A regular file (`100644`) with the content.
    File,
    /// An executable file (`100755`) with the content.
    Executable,
    /// A symbolic link (`120000`) to the content without its trailing newline.
    Symlink,
    /// A regular file (`100644`) with the content without its trailing newline: what git writes
    /// for a symbolic link of that content with `core.symlinks=false`.
    LinkText,
    /// A submodule (`160000`) at the commit of the content.
    Gitlink,
}

/// A file of a tree, the index or the worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item {
    /// The content.
    pub content: Content,
    /// The kind of file.
    pub kind: Kind,
}

impl Item {
    /// Parse a content token with an optional suffix: `*` for an executable file, `@` for a
    /// symbolic link, `%` for a regular file with the link's content. `G1`, `G2` and `G3` are
    /// gitlinks to the commits S1, S2 and S3 of the submodule's repository.
    fn parse(token: &'static str) -> Option<Item> {
        if token == "-" {
            return None;
        }
        if let Some(n @ (b'1'..=b'3')) = token.strip_prefix('G').and_then(single_byte) {
            return Some(Item {
                content: Content::Commit(n - b'0'),
                kind: Kind::Gitlink,
            });
        }
        let (content, kind) = match token.as_bytes().last() {
            Some(b'*') => (&token[..token.len() - 1], Kind::Executable),
            Some(b'@') => (&token[..token.len() - 1], Kind::Symlink),
            Some(b'%') => (&token[..token.len() - 1], Kind::LinkText),
            _ => (token, Kind::File),
        };
        Some(Item {
            content: Content::parse(content),
            kind,
        })
    }

    /// The bytes of the blob, or the target of the symbolic link.
    pub fn bytes(self) -> &'static str {
        match self.kind {
            Kind::File | Kind::Executable => self.content.as_str(),
            Kind::Symlink | Kind::LinkText => self.content.as_str().trim_end_matches('\n'),
            Kind::Gitlink => panic!("a gitlink has no content"),
        }
    }

    /// The kind of tree entry that records the item.
    pub fn entry_kind(self) -> EntryKind {
        match self.kind {
            Kind::File | Kind::LinkText => EntryKind::File,
            Kind::Executable => EntryKind::Executable,
            Kind::Symlink => EntryKind::Symlink,
            Kind::Gitlink => EntryKind::Submodule,
        }
    }
}

/// The byte of a one-byte string.
fn single_byte(text: &str) -> Option<u8> {
    match text.as_bytes() {
        [byte] => Some(*byte),
        _ => None,
    }
}

/// The index entry of a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Staged {
    Absent,
    Item(Item),
    IntentToAdd,
}

/// What the worktree has at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Present {
    Absent,
    Item(Item),
    /// A directory with the file `inner`.
    Directory,
    /// A directory, created empty if there is none; what is in it is left.
    EmptyDirectory,
    /// A clone of the submodule's repository with a `.git` directory, with the commit S1, S2
    /// or S3 (1 to 3) checked out and detached.
    Clone(u8),
    /// A clone of the submodule's repository at S1 whose repository is in `.git/modules/<path>`
    /// of the worktree's repository, with a `.git` file that points there by a relative path.
    GitFile,
}

/// One path of a scenario.
#[derive(Debug, Clone)]
struct PathSpec {
    path: &'static str,
    head: Option<Item>,
    target: Option<Item>,
    index: Staged,
    worktree: Present,
}

impl PathSpec {
    /// Parse `"<path> <HEAD> <target> <index> <worktree>"`, where each state is an item or `-` for
    /// absent. An item is a content (`A`, `B`, `C`, `D`, `Bx`, `E` for empty, `O` and `Of` for
    /// paths outside the worktree, and the tokens of [`Content::parse`]), followed by `*` for an
    /// executable file, `@` for a symbolic link to the content without its newline, or `%` for a
    /// regular file with that link's content, or a gitlink `G1` to `G3` (not in the worktree). The
    /// index may also be `ITA` (intent-to-add) and the worktree `DIR` (a directory with a file),
    /// `EMPTY` (a directory, as git leaves it at a gitlink's path), `SUB1` to `SUB3` (a clone of
    /// the submodule) or `GF1` (a clone with a `.git` file). `-` in the worktree of a path that
    /// `HEAD` or the index has as a gitlink removes the empty directory git left there.
    fn parse(spec: &'static str) -> PathSpec {
        let tokens: Vec<&'static str> = spec.split(' ').collect();
        let [path, head, target, index, worktree] = tokens[..] else {
            panic!("malformed path spec {spec:?}");
        };
        PathSpec {
            path,
            head: Item::parse(head),
            target: Item::parse(target),
            index: match index {
                "ITA" => Staged::IntentToAdd,
                other => Item::parse(other).map_or(Staged::Absent, Staged::Item),
            },
            worktree: match worktree {
                "DIR" => Present::Directory,
                "EMPTY" => Present::EmptyDirectory,
                "GF1" => Present::GitFile,
                other => match other.strip_prefix("SUB").and_then(single_byte) {
                    Some(n @ (b'1'..=b'3')) => Present::Clone(n - b'0'),
                    _ => Item::parse(other).map_or(Present::Absent, Present::Item),
                },
            },
        }
    }
}

impl PathSpec {
    /// Whether `HEAD` or the index has a gitlink at the path.
    fn has_gitlink(&self) -> bool {
        self.head.is_some_and(|item| item.kind == Kind::Gitlink)
            || matches!(self.index, Staged::Item(item) if item.kind == Kind::Gitlink)
    }
}

/// Create the submodules' repository at `dir` in `format`: the commit S1 with the file `f`
/// (`s1`), its child S2 on `main` changing `f` to `s2`, and S3 on the branch `other`, a child of
/// S1 adding the file `g` (`s3`). Return the ids of S1, S2 and S3, which are the same for every
/// build, as git's identity and dates are fixed.
fn submodule_source(dir: &Path, format: Format) -> [String; 3] {
    git::init(dir, format, false);
    let s1 = git::commit(dir, "f", "s1\n", "S1");
    git::run(dir, &["branch", "other"]);
    let s2 = git::commit(dir, "f", "s2\n", "S2");
    git::run(dir, &["checkout", "--quiet", "other"]);
    let s3 = git::commit(dir, "g", "s3\n", "S3");
    git::run(dir, &["checkout", "--quiet", "main"]);
    [s1, s2, s3]
}

/// A function that changes a built repository further.
pub type Hook = fn(&Repo);

/// How a scenario is built.
#[derive(Debug, Clone)]
enum Build {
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
    build: Build,
    config: &'static [(&'static str, &'static str)],
    hook: Option<Hook>,
    refresh: bool,
    settle: bool,
}

impl Scenario {
    fn paths(id: &'static str, paths: &[&'static str]) -> Scenario {
        Scenario {
            id,
            build: Build::Paths(paths.iter().map(|spec| PathSpec::parse(spec)).collect()),
            config: &[],
            hook: None,
            refresh: true,
            settle: false,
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
            build: Build::Conflict {
                path,
                others,
                target,
            },
            config: &[],
            hook: None,
            refresh: true,
            settle: false,
        }
    }

    fn then(mut self, hook: Hook) -> Scenario {
        self.hook = Some(hook);
        self
    }

    /// Set `config` (key and value pairs) in the repository before anything is checked out.
    fn with_config(mut self, config: &'static [(&'static str, &'static str)]) -> Scenario {
        self.config = config;
        self
    }

    /// Leave the index as the local changes left it, since the file metadata is the subject.
    fn without_refresh(mut self) -> Scenario {
        self.refresh = false;
        self
    }

    /// Give the tracked files a modification time long ago and refresh the index before the hook
    /// runs, so that no entry is racily clean by chance. Where a checkout changes the attributes,
    /// whether git smudges a kept entry depends on it.
    fn settled(mut self) -> Scenario {
        self.settle = true;
        self
    }

    /// Whether the scenario has gitlinks or submodules in the worktree.
    fn uses_submodules(&self) -> bool {
        let Build::Paths(paths) = &self.build else {
            return false;
        };
        let gitlink = |item: Option<Item>| item.is_some_and(|item| item.kind == Kind::Gitlink);
        paths.iter().any(|spec| {
            gitlink(spec.head)
                || gitlink(spec.target)
                || matches!(spec.index, Staged::Item(item) if item.kind == Kind::Gitlink)
                || matches!(spec.worktree, Present::Clone(_) | Present::GitFile)
        })
    }

    /// Build the scenario in a new temporary directory.
    pub fn build(&self, format: Format) -> Repo {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let path = dir.path().join("repo");
        let outside = dir.path().join("outside");
        // Content that a checkout following a symbolic link out of the worktree could change.
        std::fs::create_dir_all(outside.join("sub"))
            .expect("create the directory outside the worktree");
        std::fs::write(outside.join("x"), "outside x\n").expect("write outside");
        std::fs::write(outside.join("sub").join("y"), "outside y\n").expect("write outside");
        git::init(&path, format, false);
        for (key, value) in self.config {
            git::run(&path, &["config", key, value]);
        }
        let source = dir.path().join("src");
        let commits = if self.uses_submodules() {
            submodule_source(&source, format)
        } else {
            Default::default()
        };
        let mut repo = Repo {
            _dir: dir,
            path,
            outside,
            source,
            commits,
            target_commit: String::new(),
            target_tree: String::new(),
        };
        match &self.build {
            Build::Paths(paths) => build_paths(&mut repo, paths),
            Build::Conflict {
                path,
                others,
                target,
            } => build_conflict(&mut repo, path, others, *target),
        }
        if self.settle {
            for path in repo.git(&["ls-files"]).lines() {
                let file = repo.path.join(path);
                if std::fs::symlink_metadata(&file).is_ok_and(|metadata| metadata.is_file()) {
                    set_mtime(&file, past());
                }
            }
            refresh(&repo);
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
    /// point to as `../outside`. It has the file `x` and the directory `sub` with the file `y`.
    pub outside: PathBuf,
    /// The repository of the submodules, next to the worktree, in scenarios with gitlinks.
    pub source: PathBuf,
    /// The commits S1, S2 and S3 of [`Repo::source`], in scenarios with gitlinks.
    commits: [String; 3],
    /// The target commit.
    pub target_commit: String,
    /// The tree of the target commit.
    pub target_tree: String,
}

/// Scenarios may leave directories without write permission, which would keep the temporary
/// directory from being removed.
impl Drop for Repo {
    fn drop(&mut self) {
        #[cfg(unix)]
        make_writable(self._dir.path());
    }
}

/// Give `dir` and every directory below it the permissions `0755`, from the top, so that
/// directories that could not be read before are entered.
#[cfg(unix)]
fn make_writable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).ok();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            make_writable(&entry.path());
        }
    }
}

impl Repo {
    /// The content of `item` in a tree: its bytes, or for a gitlink the id of its commit.
    fn content_of(&self, item: Item) -> String {
        match item.content {
            Content::Commit(n) => self.commit(n).to_owned(),
            _ => item.bytes().to_owned(),
        }
    }

    /// Run git in the worktree, panic unless it succeeds, and return its trimmed output.
    pub fn git(&self, args: &[&str]) -> String {
        git::run(&self.path, args)
    }

    /// The path of the index file.
    pub fn index_path(&self) -> PathBuf {
        self.path.join(".git").join("index")
    }

    /// Write `content` to the regular file `path` in the worktree, replacing what is at the path
    /// and files that are in the way of its parent directories. Symbolic links are replaced, not
    /// followed.
    pub fn write(&self, path: &str, content: &str) {
        let file = self.clear(path);
        std::fs::write(file, content).expect("write file");
    }

    /// Write `item` to `path` in the worktree, like [`Repo::write`].
    pub fn write_item(&self, path: &str, item: Item) {
        let file = self.clear(path);
        match item.kind {
            Kind::File | Kind::LinkText => {
                std::fs::write(file, item.bytes()).expect("write file");
            }
            Kind::Executable => {
                std::fs::write(&file, item.bytes()).expect("write file");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755))
                        .expect("make the file executable");
                }
            }
            Kind::Symlink => symlink(item.bytes(), &file),
            Kind::Gitlink => panic!("a gitlink is not written to the worktree"),
        }
    }

    /// Remove what is at `path` (other than a directory with something in it) and files in the
    /// way of its parents, create the parents, and return the absolute path.
    fn clear(&self, path: &str) -> PathBuf {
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
        // The empty directory git leaves at a gitlink's path.
        self.remove_empty_dir(path);
        self.remove_file(path);
        file
    }

    /// Whether the worktree has exactly `item` at `path`: a symbolic link with its target, or a
    /// regular file with its content and, on Unix, the owner's executable bit if it is an
    /// executable file.
    fn has(&self, path: &str, item: Item) -> bool {
        let file = self.path.join(path);
        let Ok(metadata) = std::fs::symlink_metadata(&file) else {
            return false;
        };
        if item.kind == Kind::Symlink {
            return metadata.is_symlink()
                && std::fs::read_link(&file)
                    .is_ok_and(|target| target.as_os_str() == item.bytes());
        }
        metadata.is_file()
            && std::fs::read(&file).is_ok_and(|content| content == item.bytes().as_bytes())
            && executable(&metadata) == (cfg!(unix) && item.kind == Kind::Executable)
    }

    /// Whether the parent directory of `path` lists exactly its name.
    fn has_name(&self, path: &str) -> bool {
        let path = Path::new(path);
        let parent = self.path.join(path.parent().expect("a relative path"));
        std::fs::read_dir(parent).is_ok_and(|entries| {
            entries
                .filter_map(Result::ok)
                .any(|entry| Some(entry.file_name().as_os_str()) == path.file_name())
        })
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

    /// The id of the commit S1, S2 or S3 (`n` from 1 to 3) of the submodule's repository.
    pub fn commit(&self, n: u8) -> &str {
        &self.commits[usize::from(n) - 1]
    }

    /// Make `path` in the worktree a clone of the submodule's repository with a `.git`
    /// directory, with the commit S`n` checked out and detached, replacing an empty directory.
    pub fn clone_submodule(&self, path: &str, n: u8) {
        self.remove_empty_dir(path);
        let dir = self.path.join(path);
        let dir = dir.to_str().expect("temporary paths are UTF-8");
        let source = self.source.to_str().expect("temporary paths are UTF-8");
        git::run(&self.path, &["clone", "--quiet", source, dir]);
        git::run(
            Path::new(dir),
            &["checkout", "--quiet", "--detach", self.commit(n)],
        );
    }

    /// Make `path` in the worktree a clone of the submodule's repository at S1 whose repository
    /// is `.git/modules/<path>`, with a `.git` file that points there by a relative path, as
    /// `git submodule` makes them.
    pub fn clone_submodule_with_git_file(&self, path: &str) {
        self.remove_empty_dir(path);
        let dir = self.path.join(path);
        let modules = self.path.join(".git/modules").join(path);
        std::fs::create_dir_all(modules.parent().expect("a parent")).expect("create directories");
        let as_str = |path: &Path| path.to_str().expect("temporary paths are UTF-8").to_owned();
        let source = as_str(&self.source);
        git::run(
            &self.path,
            &[
                "clone",
                "--quiet",
                &format!("--separate-git-dir={}", as_str(&modules)),
                &source,
                &as_str(&dir),
            ],
        );
        let depth = Path::new(path).components().count();
        std::fs::write(
            dir.join(".git"),
            format!("gitdir: {}.git/modules/{path}\n", "../".repeat(depth)),
        )
        .expect("write the .git file");
        git::run(&dir, &["checkout", "--quiet", "--detach", self.commit(1)]);
    }

    /// Remove the directory `path` in the worktree if it is empty.
    fn remove_empty_dir(&self, path: &str) {
        let dir = self.path.join(path);
        let empty = std::fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.is_dir())
            && std::fs::read_dir(&dir).is_ok_and(|mut entries| entries.next().is_none());
        if empty {
            std::fs::remove_dir(dir).expect("remove the empty directory");
        }
    }

    /// Create the directory `path` in the worktree, with its parents.
    pub fn mkdir(&self, path: &str) {
        std::fs::create_dir_all(self.path.join(path)).expect("create directory");
    }

    /// Make `path` in the worktree a repository of its own, with a file `f` that it does not
    /// track.
    pub fn nested_repo(&self, path: &str) {
        let dir = self.path.join(path);
        git::init(&dir, Format::Sha1, false);
        std::fs::write(dir.join("f"), Content::C.as_str()).expect("write file");
    }

    /// Set the permission bits of `path` in the worktree.
    #[cfg(unix)]
    pub fn chmod(&self, path: &str, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(self.path.join(path), std::fs::Permissions::from_mode(mode))
            .expect("change the permissions");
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

#[cfg(unix)]
fn symlink(target: &str, link: &Path) {
    std::os::unix::fs::symlink(target, link).expect("create symbolic link");
}

#[cfg(not(unix))]
fn symlink(target: &str, link: &Path) {
    std::os::windows::fs::symlink_file(target, link).expect("create symbolic link");
}

/// Whether the owner's executable bit is set. Off Unix, files have none.
fn executable(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o100 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

fn build_paths(repo: &mut Repo, paths: &[PathSpec]) {
    let keep = PathSpec::parse("keep A A A A");
    let paths: Vec<&PathSpec> = std::iter::once(&keep).chain(paths).collect();
    let tree = |repo: &Repo, items: Vec<(&'static str, Item)>| -> String {
        let entries: Vec<(EntryKind, &str, String)> = items
            .into_iter()
            .map(|(path, item)| (item.entry_kind(), path, repo.content_of(item)))
            .collect();
        let entries: Vec<(EntryKind, &str, &str)> = entries
            .iter()
            .map(|(kind, path, content)| (*kind, *path, content.as_str()))
            .collect();
        git::tree(&repo.path, &entries)
    };
    // HEAD, checked out by git with the scenario's configuration. Gitlinks get an empty
    // directory.
    let head_tree = tree(
        repo,
        paths
            .iter()
            .filter_map(|spec| spec.head.map(|item| (spec.path, item)))
            .collect(),
    );
    let head = git::commit_tree(&repo.path, &head_tree, &[], "head");
    repo.git(&["reset", "--quiet", "--hard", &head]);
    repo.target_tree = tree(
        repo,
        paths
            .iter()
            .filter_map(|spec| spec.target.map(|item| (spec.path, item)))
            .collect(),
    );
    repo.target_commit = git::commit_tree(&repo.path, &repo.target_tree, &[&head], "target");

    // The index, changing only the paths whose entry differs from HEAD. A staged entry's file
    // is written and the index refreshed, so that the entry records the metadata of a file
    // with its content, as `git add` would.
    for spec in &paths {
        let staged = match (spec.index, spec.head) {
            (Staged::Absent, None) => continue,
            (Staged::Item(item), Some(head)) if item == head => continue,
            (staged, _) => staged,
        };
        match staged {
            Staged::Absent => {
                repo.git(&["rm", "--cached", "--quiet", "--", spec.path]);
            }
            // Neither written to the worktree nor stored: the commit is not in the repository.
            Staged::Item(item) if item.kind == Kind::Gitlink => {
                repo.git(&[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{},{}", repo.content_of(item), spec.path),
                ]);
            }
            Staged::Item(item) => {
                repo.write_item(spec.path, item);
                let id = git::blob(&repo.path, item.bytes().as_bytes());
                let mode = match item.entry_kind() {
                    EntryKind::File => "100644",
                    EntryKind::Executable => "100755",
                    _ => "120000",
                };
                repo.git(&[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("{mode},{id},{}", spec.path),
                ]);
            }
            Staged::IntentToAdd => {
                if spec.head.is_some() {
                    repo.git(&["rm", "--cached", "--quiet", "--", spec.path]);
                }
                let Present::Item(item) = spec.worktree else {
                    panic!("an intent-to-add entry needs a file in the worktree");
                };
                repo.write_item(spec.path, item);
                repo.git(&["add", "--intent-to-add", "--", spec.path]);
            }
        }
    }
    refresh(repo);
    // The worktree, writing only the files that differ, so that the others keep their file
    // metadata.
    for spec in &paths {
        match spec.worktree {
            // Under its exact name only: a filesystem that ignores case would find another
            // path of the scenario for it.
            Present::Absent => {
                if repo.has_name(spec.path) {
                    repo.remove_file(spec.path);
                    if spec.has_gitlink() {
                        repo.remove_empty_dir(spec.path);
                    }
                }
            }
            Present::Directory => {
                repo.remove_file(spec.path);
                repo.write(&format!("{}/inner", spec.path), Content::D.as_str());
            }
            Present::EmptyDirectory => {
                repo.remove_file(spec.path);
                repo.mkdir(spec.path);
            }
            Present::Clone(n) => {
                repo.remove_file(spec.path);
                repo.clone_submodule(spec.path, n);
            }
            Present::GitFile => {
                repo.remove_file(spec.path);
                repo.clone_submodule_with_git_file(spec.path);
            }
            // A regular file that the index and `HEAD` have as the worktree does stays as git
            // wrote it, converted for the worktree. A scenario that needs other bytes there
            // writes them in a hook.
            Present::Item(item) => {
                let as_written = spec.head == Some(item)
                    && spec.index == Staged::Item(item)
                    && matches!(item.kind, Kind::File | Kind::Executable)
                    && std::fs::symlink_metadata(repo.path.join(spec.path))
                        .is_ok_and(|metadata| metadata.is_file());
                if !as_written && !repo.has(spec.path, item) {
                    repo.write_item(spec.path, item);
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

/// Make the entry of `path` racily clean whatever the second: the file gets a modification time
/// in the future, which the index records on refresh, after its own modification time.
fn make_racy(repo: &Repo, path: &str) {
    set_mtime(&repo.path.join(path), future());
    refresh(repo);
}

/// Like [`make_racy`], then write `content` of the same size to `path` and restore the
/// modification time that the index records, which refresh does not update for a changed file.
fn make_racy_with(repo: &Repo, path: &str, content: &str) {
    let file = repo.path.join(path);
    let time = future();
    set_mtime(&file, time);
    refresh(repo);
    assert_eq!(
        std::fs::metadata(&file).expect("file").len(),
        content.len() as u64,
        "the same size"
    );
    std::fs::write(&file, content).expect("write file");
    set_mtime(&file, time);
}

/// Give `path` a modification time in another second than the index records, before it and
/// before [`past`], which settled scenarios record, so that the entry is neither racy nor matches
/// the file's metadata. The scenario must not refresh.
fn make_touched(repo: &Repo, path: &str) {
    set_mtime(
        &repo.path.join(path),
        past() - Duration::from_secs(24 * 60 * 60),
    );
}

/// Append `text` to the repository's configuration file as it is, for values that `git config`
/// does not write, such as a key without a value, and values that git refuses to read.
fn append_config(repo: &Repo, text: &str) {
    use std::io::Write;

    std::fs::File::options()
        .append(true)
        .open(repo.path.join(".git").join("config"))
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .expect("append to the configuration");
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
    // Executable files and symbolic links where `core.fileMode` and `core.symlinks` are false,
    // as Git for Windows sets them.
    scenarios.extend([
        s("filemode_off_new_executable", &["n - A* - -"]).with_config(FILEMODE_OFF),
        s("filemode_off_executable_bit_added", &["f A A* A A"]).with_config(FILEMODE_OFF),
        s("filemode_off_executable_bit_in_worktree", &["f A C A A*"]).with_config(FILEMODE_OFF),
        s(
            "filemode_off_kept_entry_keeps_its_mode",
            &["f A* A* A* A", "g A C A A"],
        )
        .with_config(FILEMODE_OFF),
        s("symlinks_off_new_link", &["l - A@ - -"]).with_config(SYMLINKS_OFF),
        s("symlinks_off_target_changes", &["l A@ B@ A@ A%"]).with_config(SYMLINKS_OFF),
        s("symlinks_off_target_changes_modified", &["l A@ B@ A@ C%"]).with_config(SYMLINKS_OFF),
        s("symlinks_off_link_removed", &["l A@ - A@ A%"]).with_config(SYMLINKS_OFF),
        s("symlinks_off_converted", &["l A@ B@ A@ A%"])
            .with_config(SYMLINKS_OFF)
            .then(|repo| repo.write(".gitattributes", "l ident\n")),
        s(
            "symlinks_off_converted_kept",
            &["l A@ A@ A@ A%", "g A C A A"],
        )
        .with_config(SYMLINKS_OFF)
        .then(|repo| repo.write(".gitattributes", "l ident\n")),
    ]);
    #[cfg(unix)]
    scenarios.extend([
        // New files, also run under a umask of 077 by the test binary `checkout_umask`.
        s(
            "new_executable_and_regular_files",
            &["x - A* - -", "y - B - -"],
        ),
        // Changes of the executable bit only, with the same blob.
        s("executable_bit_added", &["f A A* A A"]),
        s("executable_bit_added_modified", &["f A A* A B"]),
        // The worktree file already has the target's mode.
        s("executable_bit_added_in_worktree", &["f A A* A A*"]),
        // gix #1784: the bit is removed from an executable file.
        s("executable_bit_removed", &["f A* A A* A*"]),
        s("executable_bit_removed_in_worktree", &["f A* A A* A"]),
        s("executable_bit_added_head_same", &["f A A A A*"]),
        // The executable bit is removed, or a file becomes a symbolic link, and the content
        // changes too.
        s("executable_bit_removed_content_changes", &["f A* C A* A*"]),
        s(
            "executable_bit_removed_content_changes_in_worktree",
            &["f A* C A* A"],
        ),
        s("file_to_link_content_changes", &["f A C@ A A"]),
        s("file_to_link_content_changes_modified", &["f A C@ A B"]),
        s("executable_bit_removed_head_same", &["f A* A* A* A"]),
        // The executable bit of the group only: the files are unchanged. A chmod changes no time
        // but that of the status change, and git compares whole seconds, so the modification time
        // is changed too: the index then records the files whatever the second.
        s("executable_bits_of_others", &["f A C A A", "g A A A A"]).then(|repo| {
            for path in ["f", "g"] {
                repo.chmod(path, 0o654);
                set_mtime(&repo.path.join(path), past());
            }
        }),
        s(
            "co6_attributes_file_link_added",
            &["attrs - Of@ - -", "a A L A A"],
        )
        .then(|repo| {
            attributes_file_at(repo, "../outside/f", "* text eol=crlf\n");
            repo.git(&["config", "core.attributesFile", "attrs"]);
        }),
        s(
            "co6_attributes_file_below_link_added",
            &["d - O@ - -", "a A L A A"],
        )
        .then(|repo| {
            attributes_file_at(repo, "../outside/f", "* text eol=crlf\n");
            repo.git(&["config", "core.attributesFile", "d/f"]);
        }),
        s(
            "executable_bits_of_others_racy",
            &["f A C A A", "g A A A A"],
        )
        .then(|repo| {
            for path in ["f", "g"] {
                repo.chmod(path, 0o654);
                make_racy(repo, path);
            }
        }),
        // A hard link outside the worktree keeps its content and mode.
        s("executable_bit_added_hard_link", &["f A A* A A"]).then(|repo| {
            std::fs::hard_link(repo.path.join("f"), repo.outside.join("h"))
                .expect("create hard link");
        }),
        // Symbolic links.
        s("link_added", &["l - A@ - -"]),
        s("link_target_changes", &["l A@ B@ A@ A@"]),
        s("link_target_changes_modified", &["l A@ B@ A@ C@"]),
        s("link_target_changes_in_worktree", &["l A@ B@ A@ B@"]),
        s("link_to_file", &["l A@ A A@ A@"]),
        s("link_to_file_replaced_by_file", &["l A@ A A@ A%"]),
        s("file_to_link", &["f A A@ A A"]),
        s("file_to_link_replaced_by_link", &["f A A@ A A@"]),
        s("link_removed", &["l A@ - A@ A@"]),
        s("link_removed_replaced_by_file", &["l A@ - A@ A%"]),
        s("link_head_same_retargeted", &["l A@ A@ A@ B@"]),
        s("link_head_same_replaced_by_file", &["l A@ A@ A@ A%"]),
        // Untracked symbolic links at new paths, the second pointing out of the worktree
        // (gix #2811: the link itself is replaced, its target is unchanged).
        s("untracked_link_at_new_link", &["n - A@ - A@"]),
        s("untracked_link_at_new_file", &["n - B - Of@"]).then(file_outside),
        // Tracked symbolic links out of the worktree, removed, replaced or changed.
        s("link_outside_removed", &["o O@ - O@ O@"]),
        s("link_outside_to_file", &["o O@ A O@ O@"]),
        s("link_outside_target_changes", &["o O@ B@ O@ O@"]),
        s("link_to_outside_file_removed", &["o Of@ - Of@ Of@"]).then(file_outside),
        s("link_to_outside_file_to_file", &["o Of@ A Of@ Of@"]).then(file_outside),
        s("link_to_outside_file_target_changes", &["o Of@ B@ Of@ Of@"]).then(file_outside),
        // A symbolic link at a path whose deletion is staged.
        s("staged_deletion_link_target_removes", &["s A - - O@"]),
        s("staged_deletion_link_target_same", &["s A A - O@"]),
        s("staged_deletion_link_target_changes", &["s A C - O@"]),
        // A symbolic link at an unmerged path.
        Scenario::conflict("unmerged_link_target_changes", "f", &[], Some(Content::D))
            .then(|repo| repo.link_outside("f")),
        Scenario::conflict("unmerged_link_target_removes", "f", &[], None)
            .then(|repo| repo.link_outside("f")),
        // A symbolic link renamed to a name that differs in case only.
        s("link_renamed_in_case", &["L A@ - A@ A@", "l - A@ - -"]),
        // With `core.symlinks=false`, a real symbolic link to the target is unchanged.
        s("symlinks_off_real_link", &["l A@ B@ A@ A@"]).with_config(SYMLINKS_OFF),
        s(
            "symlinks_off_real_link_head_same",
            &["l A@ A@ A@ A@", "g A C A A"],
        )
        .with_config(SYMLINKS_OFF),
        s("symlinks_off_real_link_modified", &["l A@ B@ A@ C@"]).with_config(SYMLINKS_OFF),
    ]);
    // Changes between files and directories (`tasks/2026-12-06-design/checkout4-investigation.md`).
    scenarios.extend([
        // Between HEAD and the target, with the index as HEAD.
        s("df_file_to_dir", &["a A - A A", "a/x - B - -"]),
        s("df_file_to_dir_modified", &["a A - A C", "a/x - B - -"]),
        s("df_file_to_dir_missing", &["a A - A -", "a/x - B - -"]),
        s("df_file_to_dir_already_dir", &["a A - A -", "a/x - B - -"])
            .then(|repo| repo.write("a/u", Content::C.as_str())),
        s("df_file_to_deep_dir", &["a A - A A", "a/b/x - B - -"]),
        s(
            "df_dir_to_file",
            &["d/x A - A A", "d/y A - A A", "d - B - -"],
        ),
        s("df_nested_dir_to_file", &["d/e/x A - A A", "d - B - -"]),
        // Below a directory that becomes empty and is removed with the files of removed paths.
        s("df_dir_to_file_in_dir", &["q/d/x A - A A", "q/d - B - -"]),
        s(
            "df_nested_dir_to_file_in_dir",
            &["q/d/e/x A - A A", "q/d - B - -"],
        ),
        s("df_dir_to_file_modified", &["d/x A - A C", "d - B - -"]),
        s("df_dir_to_file_untracked", &["d/x A - A A", "d - B - -"]).then(untracked_d_u),
        s(
            "df_dir_to_file_untracked_nested",
            &["d/x A - A A", "d - B - -"],
        )
        .then(|repo| repo.write("d/e/u", Content::C.as_str())),
        s("df_dir_to_file_ignored", &["d/x A - A A", "d - B - -"]).then(|repo| {
            untracked_d_u(repo);
            repo.exclude("d/u");
        }),
        s(
            "df_dir_to_file_ignored_directory",
            &["d/x A - A A", "d - B - -"],
        )
        .then(|repo| {
            repo.write("d/build/u", Content::C.as_str());
            repo.exclude("build/");
        }),
        s(
            "df_dir_to_file_ignored_and_untracked",
            &["d/x A - A A", "d - B - -"],
        )
        .then(|repo| {
            untracked_d_u(repo);
            repo.exclude("d/u");
            repo.write("d/v", Content::C.as_str());
        }),
        s("df_dir_to_file_empty_dir", &["d/x A - A A", "d - B - -"]).then(|repo| repo.mkdir("d/e")),
        s("df_dir_to_file_missing", &["d/x A - A -", "d - B - -"]),
        s("df_dir_to_file_missing_dir", &["d/x A - A -", "d - B - -"]).then(|repo| {
            std::fs::remove_dir(repo.path.join("d")).expect("remove directory");
        }),
        s("df_dir_to_file_file", &["d/x A - A A", "d - B - -"]).then(file_at_d),
        s("df_dir_to_file_nested_repo", &["d/x A - A A", "d - B - -"])
            .then(|repo| repo.nested_repo("d/n")),
        // With the index.
        s(
            "df_staged_change_file_to_dir",
            &["a A - C C", "a/x - B - -"],
        ),
        s(
            "df_staged_deletion_file_to_dir",
            &["a A - - A", "a/x - B - -"],
        ),
        s(
            "df_staged_change_dir_to_file",
            &["d/x A - C C", "d/y A - A A", "d - B - -"],
        ),
        s(
            "df_staged_addition_dir_to_file",
            &["d/x A - A A", "d/y - - B B", "d - B - -"],
        ),
        s(
            "df_intent_to_add_dir_to_file",
            &["d/x A - A A", "d/y - - ITA B", "d - B - -", "z A C A B"],
        ),
        s(
            "df_staged_deletion_dir_to_file",
            &["d/x A - - A", "d - B - -"],
        ),
        s("df_index_has_the_target_dir", &["a A - - -", "a/x - B B B"]),
        s("df_staged_file_head_dir", &["s/x A A - -"]).then(|repo| {
            std::fs::remove_dir(repo.path.join("s")).expect("remove directory");
            repo.write("s", Content::B.as_str());
            repo.git(&["add", "s"]);
        }),
        // A directory at a new file's path.
        s("df_new_file_dir_ignored_and_untracked", &["n - B - -"]).then(|repo| {
            repo.write("n/u", Content::C.as_str());
            repo.exclude("n/u");
            repo.write("n/v", Content::C.as_str());
        }),
        s("df_new_file_dir_ignored_deep", &["n - B - -"]).then(|repo| {
            repo.write("n/m/u", Content::C.as_str());
            repo.exclude("u");
        }),
        s("df_new_file_dir_empty", &["n - B - -"]).then(|repo| repo.mkdir("n/e/f")),
        s("df_new_file_dir_nested_repo", &["n - B - -"]).then(|repo| repo.nested_repo("n")),
        // A directory at a tracked file's path.
        s(
            "df_tracked_dir_target_removes_empty",
            &["d/f A A A A", "g A - A -"],
        )
        .then(|repo| repo.mkdir("g")),
        s(
            "df_tracked_dir_target_removes_ignored",
            &["d/f A A A A", "g A - A -"],
        )
        .then(|repo| {
            repo.write("g/u", Content::C.as_str());
            repo.exclude("g/u");
        }),
        s(
            "df_tracked_dir_below_new_file",
            &["d/x A - A -", "d - B - -"],
        )
        .then(|repo| repo.write("d/x/u", Content::C.as_str())),
        // A directory at a path whose deletion is staged.
        s("df_staged_deletion_dir_target_removes", &["s A - - -"]).then(|repo| repo.mkdir("s")),
        s(
            "df_staged_deletion_dir_untracked_target_removes",
            &["s A - - -"],
        )
        .then(untracked_s_u),
        s(
            "df_staged_deletion_dir_untracked_target_same",
            &["s A A - -"],
        )
        .then(untracked_s_u),
        s(
            "df_staged_deletion_dir_untracked_target_changes",
            &["s A C - -"],
        )
        .then(untracked_s_u),
        // The order of refusals: `d` and the paths below it come where `d` sorts, before
        // `d.txt`, `d-x` and `d0`.
        s(
            "df_order_changed_and_untracked",
            &["d/x A - A C", "d - B - -"],
        )
        .then(untracked_d_u),
        s(
            "df_order_untracked_dot",
            &["d/x A - A A", "d - B - -", "d.txt A C A B"],
        )
        .then(untracked_d_u),
        s(
            "df_order_untracked_dash",
            &["d/x A - A A", "d - B - -", "d-x A C A B"],
        )
        .then(untracked_d_u),
        s(
            "df_order_untracked_zero",
            &["d/x A - A A", "d - B - -", "d0 A C A B"],
        )
        .then(untracked_d_u),
        s(
            "df_order_changed_dot",
            &["d/x A - A C", "d - B - -", "d.txt A C A B"],
        ),
        s("df_order_new_file_dir_dot", &["n - B - -", "n.txt A C A B"])
            .then(|repo| repo.write("n/u", Content::C.as_str())),
        s(
            "df_order_file_to_dir_dot",
            &["a A - A C", "a/x - B - -", "a.txt A C A B"],
        ),
        s(
            "df_order_staged_deletion_file_to_dir_dot",
            &["a A - - C", "a/x - B - -", "a.txt A C A B"],
        ),
    ]);
    #[cfg(unix)]
    scenarios.extend([
        // Symbolic links.
        s("df_file_to_dir_link_outside", &["a A - A -", "a/x - B - -"])
            .then(|repo| repo.link_outside("a")),
        s(
            "df_dir_to_file_untracked_link",
            &["d/x A - A A", "d - B - -"],
        )
        .then(|repo| repo.link_outside("d/l")),
        s(
            "df_dir_to_file_tracked_link",
            &["d/l A@ - A@ A@", "d - B - -"],
        ),
        s("df_dir_to_file_link_outside", &["d/x A - A A", "d - B - -"])
            .then(|repo| repo.link_outside("d")),
        s("df_new_file_dir_untracked_link", &["n - B - -"]).then(|repo| {
            repo.mkdir("n");
            repo.link_outside("n/l");
        }),
        s("df_new_file_dir_ignored_link", &["n - B - -"]).then(|repo| {
            repo.mkdir("n");
            repo.link_outside("n/l");
            repo.exclude("n/l");
        }),
        // A directory that cannot be emptied: git stops at the first entry it cannot remove.
        // `d/r` and `n/r` cannot be written.
        s(
            "df_fail_one",
            &[
                "a A C A A",
                "d/x A - A A",
                "d - B - -",
                "q A - A A",
                "z A C A A",
            ],
        )
        .then(|repo| {
            for path in ["d/a_file", "d/q/s/t", "d/r/u", "d/zz"] {
                repo.write(path, Content::C.as_str());
            }
            repo.chmod("d/r", 0o555);
        }),
        s(
            "df_fail_first_of_two",
            &[
                "a A C A A",
                "d/x A - A A",
                "d - B - -",
                "n/x A - A A",
                "n - B - -",
                "z A C A A",
            ],
        )
        .then(|repo| {
            repo.write("d/r/u", Content::C.as_str());
            repo.chmod("d/r", 0o555);
            repo.write("n/u", Content::C.as_str());
        }),
        s(
            "df_fail_second_of_two",
            &[
                "a A C A A",
                "d/x A - A A",
                "d - B - -",
                "n/x A - A A",
                "n - B - -",
                "z A C A A",
            ],
        )
        .then(|repo| {
            repo.write("d/u", Content::C.as_str());
            repo.write("n/r/u", Content::C.as_str());
            repo.chmod("n/r", 0o555);
        }),
        s("df_fail_ignored", &["a A C A A", "n - B - -"]).then(|repo| {
            repo.write("n/r/u", Content::C.as_str());
            repo.exclude("u");
            repo.chmod("n/r", 0o555);
        }),
    ]);
    // Names that APFS takes for the same and `fs_key` does not: `\u{17f}` (long s) and `s`,
    // `\u{df}` (sharp s) and `ss`. Where the filesystem distinguishes case, they are different
    // names.
    #[cfg(unix)]
    for (config, ids) in [
        (
            IGNORE_CASE,
            [
                "fold_long_s_to_dir",
                "fold_dir_to_long_s",
                "fold_dir_to_long_s_untracked",
                "fold_new_long_s_over_dir",
                "fold_sharp_s_to_dir",
                "fold_dir_to_sharp_s_untracked",
            ],
        ),
        (
            CASE_OFF,
            [
                "fold_long_s_to_dir_case_off",
                "fold_dir_to_long_s_case_off",
                "fold_dir_to_long_s_untracked_case_off",
                "fold_new_long_s_over_dir_case_off",
                "fold_sharp_s_to_dir_case_off",
                "fold_dir_to_sharp_s_untracked_case_off",
            ],
        ),
    ] {
        let [
            long_s_to_dir,
            dir_to_long_s,
            dir_to_long_s_untracked,
            new_long_s,
            sharp_s,
            dir_to_sharp_s,
        ] = ids;
        scenarios.extend(
            [
                s(long_s_to_dir, &["\u{17f} A - A A", "s/x - B - -"]),
                s(dir_to_long_s, &["s/x A - A A", "\u{17f} - B - -"]),
                s(dir_to_long_s_untracked, &["s/x A - A A", "\u{17f} - B - -"]).then(untracked_s_u),
                s(new_long_s, &["\u{17f} - B - -"]).then(untracked_s_u),
                s(sharp_s, &["\u{df} A - A A", "ss/x - B - -"]),
                s(dir_to_sharp_s, &["ss/x A - A A", "\u{df} - B - -"])
                    .then(|repo| repo.write("ss/u", Content::C.as_str())),
            ]
            .map(|scenario| scenario.with_config(config)),
        );
    }
    // Submodules (gitlinks), as git handles them without `submodule.recurse`
    // (`tasks/2026-12-06-design/checkout5-investigation.md`). `G1` to `G3` point to the commits
    // S1 to S3 of the submodule's repository, `SUB1` to `SUB3` are clones at those commits.
    scenarios.extend([
        // The target adds a gitlink.
        s("add_absent", &["sub - G1 - -"]),
        s("add_emptydir", &["sub - G1 - EMPTY"]),
        s("add_plaindir", &["sub - G1 - EMPTY"]).then(untracked_sub_u),
        s("add_clone_same", &["sub - G1 - SUB1"]),
        s("add_clone_other", &["sub - G1 - SUB2"]).then(changes_in_sub),
        s("add_file", &["sub - G1 - C"]),
        s("add_ignored", &["sub - G1 - C"]).then(|repo| repo.exclude("sub")),
        s("add_nested_absent", &["x/sub - G1 - -"]),
        s("add_nested_file", &["x/sub - G1 - -"]).then(|repo| repo.write("x", Content::C.as_str())),
        s("add_two_level", &["p A - A A", "p/sub - G1 - -"]),
        s("add_other_case", &["sub - G1 - -"])
            .with_config(IGNORE_CASE)
            .then(|repo| repo.mkdir("SUB")),
        // A new gitlink over a directory with something in it is refused whatever git does, as
        // git updates the submodule with `submodule.recurse` set where gitperoxide cannot see
        // it. Directories that hold only directories, or only files that the checkout removes,
        // are not.
        s("add_emptydir_nested", &["sub - G1 - EMPTY"]).then(|repo| repo.mkdir("sub/e/f")),
        s("add_plaindir_deep", &["sub - G1 - EMPTY"]).then(|repo| {
            repo.mkdir("sub/d");
            repo.write("sub/d/u", Content::C.as_str());
        }),
        s("add_clone_same_untr", &["sub - G1 - SUB1"]).then(untracked_sub_u),
        s("add_gitfile", &["sub - G1 - GF1"]),
        s("add_gitfile_untr", &["sub - G1 - GF1"]).then(untracked_sub_u),
        s("add_bare_git", &["sub - G1 - EMPTY"]).then(|repo| repo.mkdir("sub/.git")),
        s(
            "rec_add_plain",
            &[".gitmodules GM GM GM GM", "sub - G1 - EMPTY"],
        )
        .then(|repo| {
            untracked_sub_u(repo);
            recurse_into_sub(repo);
        }),
        s(
            "rec_add_clone",
            &[".gitmodules GM GM GM GM", "sub - G1 - SUB1"],
        )
        .then(recurse_into_sub),
        // The target changes a gitlink.
        s("chg_clone_old", &["sub G1 G2 G1 SUB1"]),
        s("chg_clone_new", &["sub G1 G2 G1 SUB2"]),
        s("chg_clone_third", &["sub G1 G2 G1 SUB3"]),
        s("chg_clone_dirty", &["sub G1 G2 G1 SUB1"]).then(changes_in_sub),
        s("chg_gitfile", &["sub G1 G2 G1 GF1"]),
        s("chg_emptydir", &["sub G1 G2 G1 EMPTY"]),
        s("chg_absent", &["sub G1 G2 G1 -"]),
        s("chg_plaindir", &["sub G1 G2 G1 EMPTY"]).then(untracked_sub_u),
        s("chg_file", &["sub G1 G2 G1 C"]),
        s("chg_brokenhead", &["sub G1 G2 G1 EMPTY"]).then(|repo| {
            repo.write("sub/.git/HEAD", "garbage\n");
        }),
        s("au_chg_file", &["sub G1 G2 G1 C"]).then(|repo| {
            repo.git(&["update-index", "--assume-unchanged", "sub"]);
        }),
        // The target removes a gitlink.
        s("rm_clone", &["sub G1 - G1 SUB1"]),
        s("rm_clone_other", &["sub G1 - G1 SUB2"]).then(changes_in_sub),
        s("rm_gitfile", &["sub G1 - G1 GF1"]),
        s("rm_emptydir", &["sub G1 - G1 EMPTY"]),
        s("rm_emptydir_nested", &["p/sub G1 - G1 EMPTY"]),
        s("rm_clone_nested", &["p/sub G1 - G1 SUB1"]),
        s("rm_absent", &["sub G1 - G1 -"]),
        s("rm_plaindir", &["sub G1 - G1 EMPTY"]).then(untracked_sub_u),
        s("rm_file", &["sub G1 - G1 C"]),
        // The target has the gitlink of HEAD.
        s("same_clone_other", &["sub G1 G1 G1 SUB2"]).then(changes_in_sub),
        s("same_absent", &["sub G1 G1 G1 -"]),
        s("same_file", &["sub G1 G1 G1 C"]),
        // Staged gitlinks.
        s("st_I_eq_M", &["sub G1 G2 G2 SUB1"]),
        s("st_I_other", &["sub G1 G2 G3 SUB3"]),
        s("st_HM_I_other", &["sub G1 G1 G2 SUB2"]),
        s("st_add_clone", &["sub - - G1 SUB1"]),
        s("st_add_empty", &["sub - - G1 EMPTY"]),
        s("st_add_M_same", &["sub - G1 G1 SUB2"]),
        s("st_add_M_other", &["sub - G2 G1 SUB1"]),
        s("st_rmcached_Mrm", &["sub G1 - - SUB1"]),
        s("st_rmcached_Mrm_empty", &["sub G1 - - EMPTY"]),
        s("st_rmcached_Msame", &["sub G1 G1 - SUB1"]),
        s("st_rmcached_Msame_empty", &["sub G1 G1 - EMPTY"]),
        s("st_rmcached_Mchg", &["sub G1 G2 - SUB1"]),
        s("st_rmcached_file", &["sub G1 - - C"]),
        s("st_rmcached_file_Msame", &["sub G1 G1 - C"]),
        // The deletion of a gitlink is staged, a directory without a repository with an
        // untracked file at its path: it is shown as untracked, and writing the gitlink would
        // hide it.
        s("st_rmcached_plain_Msame", &["sub G1 G1 - EMPTY"]).then(untracked_sub_u),
        s("st_rmcached_plain_Mchg", &["sub G1 G2 - EMPTY"]).then(untracked_sub_u),
        // The index replaces `HEAD`'s gitlink by `sub/x`; the target has the gitlink again.
        s("st_g_to_dir_Mback", &["sub G1 G1 - EMPTY", "sub/x - - A A"]).then(untracked_sub_u),
        // The same where the worktree has `SUB` only, which a filesystem that ignores case finds
        // for `sub`; and a tracked file `sub` replaced by `SUB/`, the target making it a gitlink.
        s("st_rmcached_case_Msame", &["sub G1 G1 - -"])
            .with_config(IGNORE_CASE)
            .then(untracked_upper_sub_u),
        s("st_rmcached_case_Mchg", &["sub G1 G2 - -"])
            .with_config(IGNORE_CASE)
            .then(untracked_upper_sub_u),
        s("t_file2g_case", &["sub A G1 A -"])
            .with_config(IGNORE_CASE)
            .then(untracked_upper_sub_u),
        // Between gitlinks and files.
        s("t_file2g", &["sub A G1 A A"]),
        s("t_file2g_mod", &["sub A G1 A C"]),
        s("t_file2g_dirat", &["sub A G1 A SUB1"]),
        s("t_file2g_dirat_plain", &["sub A G1 A A"]).then(untracked_sub_u),
        s("t_g2file_empty", &["sub G1 A G1 EMPTY"]),
        s("t_g2file_emptysub", &["sub G1 A G1 EMPTY"]).then(|repo| repo.mkdir("sub/e")),
        s("t_g2file_absent", &["sub G1 A G1 -"]),
        s("t_g2file_clone", &["sub G1 A G1 SUB1"]),
        s("t_g2file_gitfile", &["sub G1 A G1 GF1"]),
        s("t_g2file_plain", &["sub G1 A G1 EMPTY"]).then(untracked_sub_u),
        s("t_g2file_ign", &["sub G1 A G1 EMPTY"]).then(|repo| {
            untracked_sub_u(repo);
            repo.exclude("u");
        }),
        // A gitlink in a directory that the target replaces by a file.
        s(
            "t_dirwithg2file",
            &["d/x A - A A", "d/sub G1 - G1 SUB1", "d - B - -"],
        ),
        s(
            "t_dirwithg2file_empty",
            &["d/x A - A A", "d/sub G1 - G1 EMPTY", "d - B - -"],
        ),
        // Between gitlinks and directories.
        s("t_dir2g", &["sub/x A - A A", "sub - G1 - -"]),
        s("t_dir2g_untr", &["sub/x A - A A", "sub - G1 - -"]).then(untracked_sub_u),
        s("t_dir2g_mod", &["sub/x A - A C", "sub - G1 - -"]),
        s("t_dir2g_nested", &["sub/x A - A A", "sub - G1 - -"])
            .then(|repo| repo.nested_repo("sub")),
        s("t_g2dir_empty", &["sub G1 - G1 EMPTY", "sub/x - A - -"]),
        s("t_g2dir_absent", &["sub G1 - G1 -", "sub/x - A - -"]),
        s("t_g2dir_clone", &["sub G1 - G1 SUB1", "sub/x - A - -"]),
        // The clone's `f` is in the way of the target's `sub/f`; the clone is made last.
        s(
            "t_g2dir_clone_collide",
            &["sub/f - A - -", "sub G1 - G1 SUB1"],
        ),
        s("st_g_M_dir", &["sub - - G1 SUB1", "sub/x - A - -"]),
        s("st_g_M_dir_empty", &["sub - - G1 EMPTY", "sub/x - A - -"]),
        s("st_dir_M_g", &["sub/x - - B B", "sub - G1 - -"]),
        s("st_g_over_dir", &["sub/x A A - A", "sub - - G1 EMPTY"]),
        s("st_del_new_g", &["sub/x A - - A", "sub - G1 - -"]),
        s("st_del_new_g_empty", &["sub/x A - - -", "sub - G1 - -"]),
        // A gitlink renamed to a name that differs in case only.
        s("g_renamed_in_case", &["Sub G1 - G1 EMPTY", "sub - G1 - -"]),
        // `submodule.recurse`.
        s("rec_chg", &[".gitmodules GM GM GM GM", "sub G1 G2 G1 SUB1"]).then(recurse_into_sub),
        s("rec_rm", &[".gitmodules GM GM GM GM", "sub G1 - G1 SUB1"]).then(recurse_into_sub),
        s("rec_nogm_chg", &["sub G1 G2 G1 SUB1"]).then(|repo| {
            repo.git(&["config", "submodule.recurse", "true"]);
        }),
        s("rec_false_chg", &["sub G1 G2 G1 SUB1"]).then(|repo| {
            repo.git(&["config", "submodule.recurse", "false"]);
        }),
    ]);
    #[cfg(unix)]
    scenarios.extend([
        // Symbolic links at gitlink paths, the directory outside the worktree unchanged.
        s("add_symlink", &["sub - G1 - O@"]),
        s("chg_symlink", &["sub G1 G2 G1 O@"]),
        s("rm_symlink", &["sub G1 - G1 O@"]),
        s("t_sym2g", &["sub O@ G1 O@ O@"]),
        s("g_to_file_link", &["sub G1 A G1 O@"]),
        s("t_g2sym_clone", &["sub G1 O@ G1 SUB1"]),
        s("t_g2sym_empty", &["sub G1 O@ G1 EMPTY"]),
        s("g_rm_link_dir_parent", &["p/sub G1 - G1 EMPTY"]).then(|repo| {
            std::fs::create_dir_all(repo.outside.join("p/sub")).expect("create outside");
            std::fs::remove_dir_all(repo.path.join("p")).expect("remove directory");
            std::os::unix::fs::symlink("../outside/p", repo.path.join("p")).expect("link");
        }),
    ]);
    // Conversions (`tasks/2026-12-06-design/checkout6-investigation.md`).
    let crlf = ".gitattributes T:*,text,eol=crlf T:*,text,eol=crlf T:*,text,eol=crlf \
                T:*,text,eol=crlf";
    let no_text_to_text = ".gitattributes T:*,-text T:*,text,eol=lf T:*,-text T:*,-text";
    let s = |id, paths| Scenario::paths(id, paths).settled();
    scenarios.extend([
        // Where the attributes come from.
        s(
            "co6_add_attributes",
            &[".gitattributes - T:*,text,eol=crlf - -", "a A L A A"],
        ),
        s(
            "co6_change_attributes",
            &[
                ".gitattributes T:*,-text T:*,text,eol=crlf T:*,-text T:*,-text",
                "a A L A A",
            ],
        ),
        s(
            "co6_staged_attributes",
            &[
                ".gitattributes - - T:*,text,eol=crlf T:*,text,eol=crlf",
                "a A L A A",
            ],
        ),
        s(
            "co6_worktree_attributes",
            &[
                ".gitattributes T:*,-text T:*,-text T:*,-text T:*,text,eol=crlf",
                "a A L A A",
            ],
        ),
        s(
            "co6_untracked_attributes",
            &["d/.gitattributes - - - T:*,text,eol=crlf", "d/a A L A A"],
        ),
        s(
            "co6_ignored_attributes",
            &["d/.gitattributes - - - T:*,text,eol=crlf", "d/a A L A A"],
        )
        .then(|repo| repo.exclude(".gitattributes")),
        s(
            "co6_nested_attributes",
            &[
                ".gitattributes - T:*,text,eol=crlf - -",
                "d/.gitattributes - T:*,-text - -",
                "a A L A A",
                "d/a A L A A",
            ],
        ),
        s(
            "co6_remove_dir_attributes_outside",
            &[
                "d/.gitattributes T:*,text,eol=crlf - T:*,text,eol=crlf T:*,text,eol=crlf",
                "d/k L L L L",
                "a A L A A",
            ],
        ),
        s(
            "co6_attributes_change_unchanged_file",
            &[
                ".gitattributes T:*,-text T:*,text,eol=crlf T:*,-text T:*,-text",
                "a A B A A",
                "k L L L L",
            ],
        ),
        // Configuration.
        s("co6_autocrlf_true", &["a A L A A", "k L L L L"]).with_config(AUTOCRLF),
        s("co6_autocrlf_input", &["a A L A A", "k L L L L"]).with_config(AUTOCRLF_INPUT),
        s(
            "co6_eol_crlf",
            &[".gitattributes - T:*,text - -", "a A L A A"],
        )
        .with_config(EOL_CRLF),
        s(
            "co6_eol_lf",
            &[".gitattributes - T:*,text - -", "a A L A A"],
        )
        .with_config(EOL_LF),
        s("co6_eol_crlf_without_text", &["a A L A A"]).with_config(EOL_CRLF),
        // `core.eol` is native: CRLF on Windows, LF elsewhere.
        s(
            "co6_text_native",
            &[".gitattributes - T:*,text - -", "a A L A A"],
        ),
        s(
            "co6_text_auto_crlf_blob",
            &[".gitattributes - T:*,text=auto,eol=crlf - -", "a A Lc A A"],
        ),
        s(
            "co6_text_auto_lf_blob",
            &[".gitattributes - T:*,text=auto,eol=crlf - -", "a A L A A"],
        ),
        s(
            "co6_text_auto_nul_blob",
            &[".gitattributes - T:*,text=auto,eol=crlf - -", "a A Nul A A"],
        ),
        s(
            "co6_crlf_attribute",
            &[".gitattributes - T:*,crlf - -", "a A L A A"],
        )
        .with_config(EOL_CRLF),
        s(
            "co6_crlf_unset",
            &[".gitattributes - T:*,-crlf - -", "a A L A A"],
        )
        .with_config(AUTOCRLF),
        s(
            "co6_text_unset",
            &[".gitattributes - T:*,-text - -", "a A L A A"],
        )
        .with_config(AUTOCRLF),
        s(
            "co6_text_crlf_blob",
            &[".gitattributes - T:*,text,eol=crlf - -", "a A Lc A A"],
        ),
        s(
            "co6_ident",
            &[".gitattributes - T:*,ident - -", "a A Id A A"],
        ),
        s(
            "co6_ident_crlf",
            &[".gitattributes - T:*,ident,text,eol=crlf - -", "a A Id A A"],
        ),
        s(
            "co6_filter_undefined",
            &[".gitattributes - T:*,filter=lfs - -", "a A L A A"],
        ),
        s(
            "co6_filter_without_value",
            &[".gitattributes - T:*,filter - -", "a A L A A"],
        ),
        s(
            "co6_filter_unset",
            &[".gitattributes - T:*,-filter - -", "a A L A A"],
        ),
        s("co6_autocrlf_yes", &["a A L A A"]).with_config(&[("core.autocrlf", "yes")]),
        s("co6_autocrlf_off", &["a A L A A"]).with_config(&[("core.autocrlf", "off")]),
        s("co6_autocrlf_2", &["a A L A A"]).with_config(&[("core.autocrlf", "2")]),
        s("co6_autocrlf_minus_1", &["a A L A A"]).with_config(&[("core.autocrlf", "-1")]),
        s("co6_autocrlf_empty", &["a A L A A"]).with_config(&[("core.autocrlf", "")]),
        s(
            "co6_long_line_2047",
            &[".gitattributes - W2047 - -", "a A L A A"],
        ),
        s(
            "co6_long_line_2047_worktree",
            &["d/.gitattributes - - - W2047", "d/a A L A A"],
        ),
        s(
            "co6_astextplain",
            &[".gitattributes - T:*,diff=astextplain - -", "a A L A A"],
        ),
        // Files as git wrote them, converted, and local changes of them.
        s("co6_written_target_changes", &[crlf, "a L B L L"]),
        s("co6_written_racy_target_changes", &[crlf, "a L B L L"])
            .then(|repo| make_racy(repo, "a")),
        // Without a refresh, with which git records the metadata of the changed file, as it
        // converts to the blob.
        s("co6_written_as_lf", &[crlf, "a L B L L"])
            .then(|repo| repo.write("a", "l1\nl2\n"))
            .without_refresh(),
        s(
            "co6_written_as_lf_unchanged",
            &[crlf, "a L L L L", "b A B A A"],
        )
        .then(|repo| repo.write("a", "l1\nl2\n"))
        .without_refresh(),
        s(
            "co6_mixed_rewritten",
            &[
                ".gitattributes T:*,text,eol=lf T:*,text,eol=lf T:*,text,eol=lf \
               T:*,text,eol=lf",
                "a Lm B Lm Lm",
            ],
        )
        .then(|repo| repo.write("a", Content::LinesMixed2.as_str())),
        s(
            "co6_safecrlf_not_round_trip",
            &[crlf, "k Lm Lm Lm Lm", "a A B A A"],
        )
        .with_config(&[("core.safecrlf", "true")])
        .then(|repo| {
            // `k` does not convert back to its blob, so whether its entry records a size depends
            // on whether git wrote the file and the index within the same second. This entry
            // never records one.
            let id = repo.git(&["rev-parse", "HEAD:k"]);
            repo.git(&["update-index", "--cacheinfo", &format!("100644,{id},k")]);
            repo.write("k", Content::LinesMixed2.as_str());
        }),
        // Entries kept by a checkout that changes the attributes.
        s(
            "co6_kept_touched",
            &[no_text_to_text, "a A B A A", "k Ac Ac Ac Ac"],
        )
        .then(|repo| make_touched(repo, "k"))
        .without_refresh(),
        s(
            "co6_kept_racy",
            &[no_text_to_text, "a A B A A", "k Ac Ac Ac Ac"],
        )
        .then(|repo| make_racy(repo, "k")),
        s(
            "co6_kept_racy_round_trip",
            &[no_text_to_text, "a A B A A", "k A A A A"],
        )
        .then(|repo| make_racy(repo, "k")),
        s("co6_racy_same", &["a A B A A", "k A A A A"]).then(|repo| make_racy(repo, "k")),
        // Without `core.trustCTime`, as the edit changes the status change time, which gix
        // compares and git does not to find racy entries.
        s("co6_racy_edited", &["a A B A A", "k A A A A"])
            .with_config(&[("core.trustCTime", "false")])
            .then(|repo| make_racy_with(repo, "k", Content::Bx.as_str()))
            .without_refresh(),
        // Files that convert to their blob, with other bytes than git writes for it.
        s(
            "co6_ident_rewritten",
            &[
                ".gitattributes T:*,ident T:*,ident T:*,ident T:*,ident",
                "a Id B Id Id",
            ],
        )
        .then(|repo| other_id(repo, "a"))
        .without_refresh(),
        s(
            "co6_ident_rewritten_kept",
            &[
                ".gitattributes T:*,ident T:*,ident T:*,ident T:*,ident",
                "a Id Id Id Id",
                "b A B A A",
            ],
        )
        .then(|repo| other_id(repo, "a"))
        .without_refresh(),
        // Touched files whose conversion git would write again.
        s("co6_touched_crlf", &[crlf, "a L B L L"])
            .then(|repo| make_touched(repo, "a"))
            .without_refresh(),
        s(
            "co6_touched_conversion_changes",
            &[
                ".gitattributes T:*,-text T:*,text,eol=crlf T:*,-text T:*,-text",
                "a A B A A",
                "k L L L L",
            ],
        )
        .then(|repo| make_touched(repo, "k"))
        .without_refresh(),
        // Conversions that are not supported.
        s(
            "co6_driver_smudge",
            &[".gitattributes - T:*,filter=x - -", "a A L A A"],
        )
        .then(|repo| append_config(repo, "[filter \"x\"]\n\tsmudge = cat\n")),
        s(
            "co6_driver_process",
            &[".gitattributes - T:*,filter=x - -", "a A L A A"],
        )
        .then(|repo| append_config(repo, "[filter \"x\"]\n\tprocess = false\n")),
        s(
            "co6_driver_touched",
            &[
                ".gitattributes T:k,filter=x T:k,filter=x T:k,filter=x T:k,filter=x",
                "a A B A A",
                "k A A A A",
            ],
        )
        .then(|repo| {
            make_touched(repo, "k");
            append_config(repo, "[filter \"x\"]\n\tclean = cat\n\tsmudge = cat\n");
        })
        .without_refresh(),
        s(
            "co6_encoding",
            &[
                ".gitattributes - T:*,working-tree-encoding=UTF-16 - -",
                "a A L A A",
            ],
        ),
        s(
            "co6_encoding_without_value",
            &[
                ".gitattributes - T:*,working-tree-encoding - -",
                "a A L A A",
            ],
        ),
        s(
            "co6_encoding_unset",
            &[
                ".gitattributes - T:*,-working-tree-encoding - -",
                "a A L A A",
            ],
        ),
        s(
            "co6_encoding_utf8",
            &[
                ".gitattributes - T:*,working-tree-encoding=UTF-8 - -",
                "a A L A A",
            ],
        ),
        s(
            "co6_ident_expanded",
            &[".gitattributes - T:*,ident - -", "a A Ide A A"],
        ),
        s(
            "co6_ident_expanded_space",
            &[".gitattributes - T:*,ident - -", "a A Ids A A"],
        ),
        s(
            "co6_remove_dir_attributes_below",
            &[
                "d/.gitattributes T:*,-text - T:*,-text T:*,-text",
                "d/a A L A A",
            ],
        ),
        s(
            "co6_remove_staged_attributes_below",
            &["d/.gitattributes - - T:*,-text T:*,-text", "d/a A L A A"],
        ),
        s("co6_autocrlf_without_value", &["a A L A A"])
            .then(|repo| append_config(repo, "[core]\n\tautocrlf\n")),
        s("co6_autocrlf_upper_input", &["a A L A A"])
            .then(|repo| append_config(repo, "[core]\n\tautocrlf = INPUT\n")),
        s("co6_safecrlf_without_value", &["a A L A A"])
            .then(|repo| append_config(repo, "[core]\n\tsafecrlf\n")),
        s("co6_eol_bogus", &["a A L A A"])
            .then(|repo| append_config(repo, "[core]\n\teol = bogus\n")),
        s("co6_eol_without_value", &["a A L A A"])
            .then(|repo| append_config(repo, "[core]\n\teol\n")),
        s(
            "co6_long_line_2048",
            &[".gitattributes - W2048 - -", "a A L A A"],
        ),
        s(
            "co6_long_line_2048_crlf",
            &[".gitattributes - W2048c - -", "a A L A A"],
        ),
        s(
            "co6_long_line_2048_worktree",
            &["d/.gitattributes - - - W2048", "d/a A L A A"],
        ),
        s(
            "co6_long_line_2048_crlf_worktree",
            &["d/.gitattributes - - - W2048c", "d/a A L A A"],
        ),
        s(
            "co6_attributes_nul",
            &[".gitattributes - Tnul - -", "a A L A A"],
        ),
        s(
            "co6_attributes_bom",
            &[".gitattributes - Tbom - -", "a A L A A"],
        ),
        s(
            "co6_index_attributes_bom",
            &[".gitattributes Tbom Tbom Tbom Tbom", "a A B A A"],
        ),
        s(
            "co6_worktree_attributes_long_line",
            &[
                ".gitattributes T:*,text T:*,text T:*,text T:*,text",
                "a A B A A",
                "k Ac Ac Ac Ac",
            ],
        )
        .then(|repo| {
            let mut text = String::from("* text\nk -text ");
            text.push_str(&"x".repeat(2048));
            text.push('\n');
            repo.write(".gitattributes", &text);
            make_touched(repo, "k");
        })
        .without_refresh(),
        s("co6_attr_tree", &["a A L A A"]).then(|repo| {
            let tree = git::tree(
                &repo.path,
                &[(EntryKind::File, ".gitattributes", "* text eol=crlf\n")],
            );
            repo.git(&["config", "attr.tree", &tree]);
        }),
        s("co6_attributes_file", &["a A L A A"]).then(|repo| {
            attributes_file(repo, "* text eol=crlf\n");
        }),
        s("co6_attributes_file_macro_definition", &["a A L A A"]).then(|repo| {
            attributes_file(repo, "[attr]mine text eol=crlf\n");
        }),
        s(
            "co6_attributes_file_macro_use",
            &[
                ".gitattributes - T:[attr]mine,text,eol=crlf - -",
                "a A L A A",
            ],
        )
        .then(|repo| {
            attributes_file(repo, "a mine\n");
        }),
        s("co6_attributes_file_astextplain", &["a A L A A"]).then(|repo| {
            attributes_file(repo, "*.doc diff=astextplain\n*.DOC diff=astextplain\n");
        }),
        // A relative path is one from the root of the worktree.
        s("co6_attributes_file_relative", &["a A L A A"]).then(|repo| {
            attributes_file_at(repo, "../outside/attributes", "* text eol=crlf\n");
        }),
        s("co6_attributes_file_empty", &["a A L A A"]).then(|repo| {
            repo.git(&["config", "core.attributesFile", ""]);
        }),
        s("co6_attributes_file_optional", &["a A L A A"]).then(|repo| {
            repo.git(&[
                "config",
                "core.attributesFile",
                ":(optional)../outside/gone",
            ]);
        }),
        s("co6_attributes_file_prefix", &["a A L A A"]).then(|repo| {
            repo.git(&[
                "config",
                "core.attributesFile",
                "%(prefix)/etc/gitattributes",
            ]);
        }),
        s("co6_attributes_file_bom", &["a A L A A"]).then(|repo| {
            attributes_file(repo, "\u{feff}* text eol=crlf\n");
        }),
        s("co6_attributes_file_nul", &["a A L A A"]).then(|repo| {
            attributes_file(repo, "#x\0\n* text eol=crlf\n");
        }),
        s("co6_attributes_file_long_line", &["a A L A A"]).then(|repo| {
            attributes_file(repo, &format!("a text eol=crlf {}\n", "x".repeat(2048)));
        }),
        s("co6_attributes_file_quoted_macro", &["a A L A A"]).then(|repo| {
            attributes_file(repo, "\"[attr]mine z\" text eol=crlf\na mine\n");
        }),
        s(
            "co6_attributes_file_overridden",
            &[".gitattributes - T:a,-text - -", "a A L A A", "b A L A A"],
        )
        .then(|repo| {
            attributes_file(repo, "* text eol=crlf\n");
        }),
        // The root defines the macro again, with names that are known by then.
        s(
            "co6_attributes_file_macro_again",
            &[".gitattributes - T:[attr]mine,text,eol=lf - -", "a A L A A"],
        )
        .then(|repo| {
            attributes_file(repo, "[attr]mine text eol=crlf filter=x\na mine\n");
            append_config(repo, "[filter \"x\"]\n\tsmudge = cat\n");
        }),
        s(
            "co6_attributes_file_unchanged",
            &["a A B A Ac", "k A A A Ac"],
        )
        .then(|repo| {
            attributes_file(repo, "* text eol=crlf\n");
        }),
        s("co6_attributes_file_modified", &["a A L A Lc"]).then(|repo| {
            attributes_file(repo, "* text eol=crlf\n");
        }),
        s("co6_attributes_file_ident", &["a A Id A A"]).then(|repo| {
            attributes_file(repo, "* ident\n");
        }),
        s("co6_attributes_file_filter_undefined", &["a A L A A"]).then(|repo| {
            attributes_file(repo, "* filter=lfs\n");
        }),
        s("co6_attributes_file_filter", &["a A L A A"]).then(|repo| {
            attributes_file(repo, "* filter=x\n");
            append_config(repo, "[filter \"x\"]\n\tsmudge = cat\n");
        }),
        s("co6_attributes_file_encoding", &["a A L A A"]).then(|repo| {
            attributes_file(repo, "* working-tree-encoding=UTF-16\n");
        }),
        // The file is in the worktree. git reads it once the first file is written.
        s(
            "co6_attributes_file_tracked",
            &[
                "attrs T:*,text,eol=crlf T:*,text,eol=crlf T:*,text,eol=crlf T:*,text,eol=crlf",
                "a A L A A",
            ],
        )
        .then(|repo| {
            repo.git(&["config", "core.attributesFile", "attrs"]);
        }),
        s(
            "co6_attributes_file_added",
            &["attrs - T:*,text,eol=crlf - -", "a A L A A", "k A A A A"],
        )
        .then(|repo| {
            repo.git(&["config", "core.attributesFile", "attrs"]);
            make_racy(repo, "k");
        }),
        s(
            "co6_attributes_file_removed",
            &[
                "attrs T:*,text,eol=crlf - T:*,text,eol=crlf T:*,text,eol=crlf",
                "a A L A A",
            ],
        )
        .then(|repo| {
            repo.git(&["config", "core.attributesFile", "attrs"]);
        }),
        s(
            "co6_attributes_file_removed_alone",
            &[
                "attrs T:*,text,eol=crlf - T:*,text,eol=crlf T:*,text,eol=crlf",
                "k A A A A",
            ],
        )
        .then(|repo| {
            repo.git(&["config", "core.attributesFile", "attrs"]);
            make_racy(repo, "k");
        }),
        s(
            "co6_attributes_file_changed",
            &[
                "attrs T:*,text,eol=crlf T:*,-text T:*,text,eol=crlf T:*,text,eol=crlf",
                "a A L A A",
            ],
        )
        .then(|repo| {
            repo.git(&["config", "core.attributesFile", "attrs"]);
        }),
        s(
            "co6_attributes_file_touched",
            &[
                "attrs T:*,text,eol=crlf T:*,text,eol=crlf T:*,text,eol=crlf T:*,text,eol=crlf",
                "a A L A A",
            ],
        )
        .then(|repo| {
            repo.git(&["config", "core.attributesFile", "attrs"]);
            make_touched(repo, "attrs");
        })
        .without_refresh(),
    ]);
    scenarios
}

/// Replace the id in the expanded `$Id: <id> $` of `path` by zeros, keeping the size: the file
/// still converts to its blob `$Id$`, but has other bytes than git writes for it.
fn other_id(repo: &Repo, path: &str) {
    let file = repo.path.join(path);
    let mut data = std::fs::read(&file).expect("read file");
    let start = data
        .windows(5)
        .position(|window| window == b"$Id: ")
        .expect("an expanded $Id$")
        + 5;
    for byte in &mut data[start..] {
        if *byte == b' ' {
            break;
        }
        *byte = b'0';
    }
    std::fs::write(&file, data).expect("write file");
}

/// Write `content` to `path`, relative to the worktree, and make that path the value of
/// `core.attributesFile`.
fn attributes_file_at(repo: &Repo, path: &str, content: &str) {
    std::fs::write(repo.path.join(path), content).expect("write the attributes file");
    repo.git(&["config", "core.attributesFile", path]);
}

/// Write `content` to a file outside the worktree and make it the global attributes file of the
/// repository with `core.attributesFile`.
fn attributes_file(repo: &Repo, content: &str) {
    let file = repo.outside.join("attributes");
    std::fs::write(&file, content).expect("write the attributes file");
    let file = file.to_str().expect("temporary paths are UTF-8");
    repo.git(&["config", "core.attributesFile", file]);
}

const AUTOCRLF: &[(&str, &str)] = &[("core.autocrlf", "true")];
const AUTOCRLF_INPUT: &[(&str, &str)] = &[("core.autocrlf", "input")];
const EOL_CRLF: &[(&str, &str)] = &[("core.eol", "crlf")];
const EOL_LF: &[(&str, &str)] = &[("core.eol", "lf")];

fn untracked_sub_u(repo: &Repo) {
    repo.write("sub/u", Content::C.as_str());
}

/// Make a directory `SUB` with an untracked file `u`.
fn untracked_upper_sub_u(repo: &Repo) {
    repo.mkdir("SUB");
    repo.write("SUB/u", Content::C.as_str());
}

/// Change the file `f` that the submodule tracks, and add an untracked `u`.
fn changes_in_sub(repo: &Repo) {
    repo.write("sub/f", Content::C.as_str());
    untracked_sub_u(repo);
}

/// Make `sub` an active submodule with `submodule.recurse`, as `git submodule init` and the
/// configuration would.
fn recurse_into_sub(repo: &Repo) {
    let url = repo.source.to_str().expect("temporary paths are UTF-8");
    repo.git(&["config", "submodule.sub.url", url]);
    repo.git(&["config", "submodule.sub.active", "true"]);
    repo.git(&["config", "submodule.recurse", "true"]);
}

const FILEMODE_OFF: &[(&str, &str)] = &[("core.fileMode", "false")];
const IGNORE_CASE: &[(&str, &str)] = &[("core.ignoreCase", "true")];
#[cfg(unix)]
const CASE_OFF: &[(&str, &str)] = &[("core.ignoreCase", "false")];
const SYMLINKS_OFF: &[(&str, &str)] = &[("core.symlinks", "false")];

/// Put the file `f` into the directory outside the worktree.
#[cfg(unix)]
fn file_outside(repo: &Repo) {
    std::fs::write(repo.outside.join("f"), "outside\n").expect("write outside");
}

fn untracked_d_u(repo: &Repo) {
    repo.write("d/u", Content::C.as_str());
}

fn untracked_s_u(repo: &Repo) {
    repo.write("s/u", Content::C.as_str());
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

//! Running the git CLI isolated from the user's configuration and environment.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use crate::objects::{self, Key, Made, Store};

/// The object format of a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    Sha1,
    Sha256,
}

impl Format {
    /// Both formats, for running a scenario once per format.
    pub const ALL: [Format; 2] = [Format::Sha1, Format::Sha256];

    /// The name `git init --object-format` takes.
    pub fn as_str(self) -> &'static str {
        match self {
            Format::Sha1 => "sha1",
            Format::Sha256 => "sha256",
        }
    }
}

/// The identity used for commits and reflogs, by git and by gix.
pub const NAME: &str = "Test User";
/// The e-mail of [`NAME`].
pub const EMAIL: &str = "test@example.com";
/// A fixed date, so that the same steps produce the same object ids.
const DATE: &str = "1700000000 +0000";

/// Environment variables that would let the caller's environment change git's behaviour.
const REMOVED_VARS: &[&str] = &[
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_ATTR_SOURCE",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "GIT_SSL_NO_VERIFY",
    "GIT_SSL_CAINFO",
    "GIT_SSL_CAPATH",
    "GIT_SSL_CERT",
    "GIT_SSL_CERT_TYPE",
    "GIT_SSL_CERT_PASSWORD_PROTECTED",
    "GIT_SSL_KEY",
    "GIT_SSL_KEY_TYPE",
    "GIT_SSL_VERSION",
    "GIT_SSL_CIPHER_LIST",
    "GIT_PROXY_SSL_CAINFO",
    "GIT_PROXY_SSL_CERT",
    "GIT_PROXY_SSL_CERT_PASSWORD_PROTECTED",
    "GIT_PROXY_SSL_KEY",
    "GIT_HTTP_PROXY_AUTHMETHOD",
];

/// Make `cmd` independent of system and global configuration and of the caller's environment.
pub fn isolate(cmd: &mut Command) {
    for var in REMOVED_VARS {
        cmd.env_remove(var);
    }
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    // The global attributes file is `$XDG_CONFIG_HOME/git/attributes` unless configured.
    let no_config_home = std::env::temp_dir().join("gitperoxide-testsuite-no-config-home");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null)
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("XDG_CONFIG_HOME", no_config_home)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_AUTHOR_NAME", NAME)
        .env("GIT_AUTHOR_EMAIL", EMAIL)
        .env("GIT_AUTHOR_DATE", DATE)
        .env("GIT_COMMITTER_NAME", NAME)
        .env("GIT_COMMITTER_EMAIL", EMAIL)
        .env("GIT_COMMITTER_DATE", DATE);
}

/// Run git in `dir` and return its output, whatever the exit status.
pub fn output(dir: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    isolate(&mut cmd);
    cmd.current_dir(dir).args(args);
    cmd.output()
        .unwrap_or_else(|err| panic!("running git {args:?}: {err}"))
}

/// Run git in `dir`, panic unless it succeeds, and return its trimmed standard output.
pub fn run(dir: &Path, args: &[&str]) -> String {
    let out = output(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("git output is UTF-8")
        .trim_end()
        .to_owned()
}

/// Create a repository at `dir` with `format`, as `git init` creates it.
///
/// The identity is written to its configuration, since gix reads it from there to write reflogs.
///
/// `git init` runs once per format and kind in a process, for a template that is kept in memory;
/// each repository is written from it. Starting git is what takes most of the time of the tests,
/// and a test suite creates many thousands of repositories.
pub fn init(dir: &Path, format: Format, bare: bool) {
    std::fs::create_dir_all(dir).expect("create repository directory");
    let git_dir = if bare {
        dir.to_owned()
    } else {
        dir.join(".git")
    };
    template(format, bare).write(&git_dir);
}

/// What `git init` made, followed by the `git config` of the identity and of `maintenance.auto`:
/// the directories in the order to create them, and the files with their content and whether they
/// are executable.
struct Template {
    dirs: Vec<PathBuf>,
    files: Vec<(PathBuf, Vec<u8>, bool)>,
}

/// The template for `format` and `bare`, made on first use.
fn template(format: Format, bare: bool) -> &'static Template {
    static TEMPLATES: [[OnceLock<Template>; 2]; 2] = [
        [OnceLock::new(), OnceLock::new()],
        [OnceLock::new(), OnceLock::new()],
    ];
    TEMPLATES[format as usize][usize::from(bare)].get_or_init(|| Template::make(format, bare))
}

impl Template {
    /// Run `git init` and `git config` in a temporary directory and read what they wrote. The
    /// directory is in the same temporary directory as the repositories of the tests, so the
    /// settings that `git init` finds by probing the filesystem are those of theirs.
    fn make(format: Format, bare: bool) -> Template {
        let scratch = tempfile::tempdir().expect("create temporary directory");
        let dir = scratch.path().join("repo");
        std::fs::create_dir_all(&dir).expect("create repository directory");
        let mut args = vec!["init", "--quiet", "--initial-branch=main"];
        let object_format = format!("--object-format={}", format.as_str());
        args.push(&object_format);
        if bare {
            args.push("--bare");
        }
        run(&dir, &args);
        run(&dir, &["config", "user.name", NAME]);
        run(&dir, &["config", "user.email", EMAIL]);
        // Otherwise, every `git commit`, `fetch` and `receive-pack` starts `git maintenance`, which
        // finds nothing to do in such small repositories.
        run(&dir, &["config", "maintenance.auto", "false"]);
        let root = if bare { dir } else { dir.join(".git") };
        let mut template = Template {
            dirs: Vec::new(),
            files: Vec::new(),
        };
        let mut pending = vec![PathBuf::new()];
        while let Some(relative) = pending.pop() {
            let mut entries: Vec<_> = std::fs::read_dir(root.join(&relative))
                .expect("readable directory")
                .map(|entry| entry.expect("readable directory entry").file_name())
                .collect();
            entries.sort();
            for name in entries {
                let relative = relative.join(name);
                let path = root.join(&relative);
                let metadata = std::fs::symlink_metadata(&path).expect("readable metadata");
                if metadata.is_dir() {
                    template.dirs.push(relative.clone());
                    pending.push(relative);
                } else if metadata.is_file() {
                    let content = std::fs::read(&path).expect("readable file");
                    template
                        .files
                        .push((relative, content, is_executable(&metadata)));
                } else {
                    // Following it would quietly write a file where `git init` makes a link.
                    panic!(
                        "`git init` made {}, neither file nor directory",
                        path.display()
                    );
                }
            }
        }
        template
    }

    /// Write the template to `git_dir`, which must be absent or empty, creating the
    /// directories and files as git creates them: directories with mode 0777 and files with 0666,
    /// or 0777 if executable, each reduced by the umask of the process at the time.
    fn write(&self, git_dir: &Path) {
        std::fs::create_dir_all(git_dir).expect("create the git directory");
        for dir in &self.dirs {
            std::fs::create_dir(git_dir.join(dir)).expect("create a directory of the template");
        }
        for (path, content, executable) in &self.files {
            use std::io::Write;

            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(if *executable { 0o777 } else { 0o666 });
            }
            #[cfg(not(unix))]
            let _ = executable;
            options
                .open(git_dir.join(path))
                .and_then(|mut file| file.write_all(content))
                .expect("write a file of the template");
        }
    }
}

#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata) -> bool {
    false
}

/// The git directory of the worktree at `worktree`, found without starting git: only where it is
/// the directory `.git`, and not that of a linked worktree.
pub fn own_git_dir(worktree: &Path) -> Option<PathBuf> {
    let dir = worktree.join(".git");
    let is_dir = std::fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.is_dir());
    (is_dir && !dir.join("commondir").exists()).then_some(dir)
}

/// Whether `id` is a whole object id.
fn is_full_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The id in the file of the ref `name`, or `None` where git has to be asked: the ref is missing,
/// packed or symbolic.
pub fn loose_ref(git_dir: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(git_dir.join(name)).ok()?;
    let id = text.trim_end();
    is_full_id(id).then(|| id.to_owned())
}

/// The commit of `HEAD` in the worktree at `dir`, read from the files where it is a loose ref.
fn head_id(dir: &Path) -> String {
    own_git_dir(dir)
        .and_then(|git_dir| {
            let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
            match head.strip_prefix("ref: ") {
                Some(name) => loose_ref(&git_dir, name.trim_end()),
                None => loose_ref(&git_dir, "HEAD"),
            }
        })
        .unwrap_or_else(|| run(dir, &["rev-parse", "HEAD"]))
}

/// Write `content` to `file` in the worktree at `dir`, commit it, and return the new commit id.
pub fn commit(dir: &Path, file: &str, content: &str, message: &str) -> String {
    std::fs::write(dir.join(file), content).expect("write file to commit");
    run(dir, &["add", file]);
    run(dir, &["commit", "--quiet", "-m", message]);
    head_id(dir)
}

/// The object id `rev` resolves to, or `None` if it does not resolve.
pub fn rev_parse(dir: &Path, rev: &str) -> Option<String> {
    let out = output(dir, &["rev-parse", "--verify", "--quiet", rev]);
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// All refs as `<id> <name>` lines.
pub fn refs(dir: &Path) -> String {
    run(dir, &["for-each-ref", "--format=%(objectname) %(refname)"])
}

/// Panic unless `git fsck --strict` finds the repository at `dir` intact.
pub fn fsck(dir: &Path) {
    run(dir, &["fsck", "--strict", "--no-progress"]);
}

/// The message of the newest reflog entry of `name`, or `None` if it has no reflog.
pub fn last_reflog_message(dir: &Path, name: &str) -> Option<String> {
    let out = output(dir, &["reflog", "show", "-n1", "--format=%gs", name]);
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// A line of a reflog, without the identity and the time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReflogLine {
    /// The ref.
    pub name: String,
    /// The previous value.
    pub previous: String,
    /// The new value.
    pub new: String,
    /// The message.
    pub message: String,
}

/// Read the reflogs below `refs/remotes/` from disk, so that refs git cannot resolve are included.
pub fn remote_reflogs(repo: &Path) -> Vec<ReflogLine> {
    reflogs_below(&repo.join(".git/logs"), "refs/remotes")
}

/// Read all reflogs of the git directory `git_dir` from disk.
pub fn reflogs(git_dir: &Path) -> Vec<ReflogLine> {
    reflogs_below(&git_dir.join("logs"), "")
}

fn reflogs_below(root: &Path, below: &str) -> Vec<ReflogLine> {
    let mut files = Vec::new();
    let mut dirs = vec![root.join(below)];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let path = entry.expect("readable directory entry").path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut lines = Vec::new();
    for file in files {
        let name = file
            .strip_prefix(root)
            .expect("below the logs directory")
            .to_str()
            .expect("UTF-8 ref name")
            .replace('\\', "/");
        let content = std::fs::read_to_string(&file).expect("readable reflog");
        for line in content.lines() {
            let (header, message) = line.split_once('\t').unwrap_or((line, ""));
            let mut fields = header.split(' ');
            lines.push(ReflogLine {
                name: name.clone(),
                previous: fields.next().unwrap_or_default().to_owned(),
                new: fields.next().unwrap_or_default().to_owned(),
                message: message.to_owned(),
            });
        }
    }
    lines
}

/// Run git in `dir` with `input` on its standard input and the extra environment variables
/// `env`, panic unless it succeeds, and return its trimmed standard output.
pub fn run_with(dir: &Path, args: &[&str], input: &[u8], env: &[(&str, &Path)]) -> String {
    use std::io::Write;
    use std::process::Stdio;

    let mut cmd = Command::new("git");
    isolate(&mut cmd);
    for (name, value) in env {
        cmd.env(name, value);
    }
    let mut child = cmd
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("running git {args:?}: {err}"));
    child
        .stdin
        .take()
        .expect("piped standard input")
        .write_all(input)
        .expect("write to git's standard input");
    let out = child
        .wait_with_output()
        .unwrap_or_else(|err| panic!("running git {args:?}: {err}"));
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("git output is UTF-8")
        .trim_end()
        .to_owned()
}

/// The kind of a tree entry made by [`tree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    /// A regular file (`100644`).
    File,
    /// An executable file (`100755`).
    Executable,
    /// A symbolic link (`120000`) to the entry's content.
    Symlink,
    /// A submodule (`160000`) at the commit whose id is the entry's content.
    Submodule,
}

/// Write a tree with `entries` (kind, path, content) to the object database of the repository at
/// `dir` and return its id. The index of the repository is not used.
///
/// git runs once for the same entries in a process; other repositories get the objects it made.
pub fn tree(dir: &Path, entries: &[(EntryKind, &str, &str)]) -> String {
    let scratch = || tempfile::tempdir().expect("create temporary directory");
    let Some(store) = Store::of(dir) else {
        return make_tree(dir, scratch().path(), entries, None);
    };
    let key = Key::tree(store.format, entries);
    if let Some(made) = objects::find(&key) {
        made.write(&store.dir);
        return made.id.clone();
    }
    // In an object directory of its own, git writes every object, and no other is there.
    let scratch = scratch();
    let new = scratch.path().join("objects");
    std::fs::create_dir(&new).expect("create an object directory");
    let id = make_tree(dir, scratch.path(), entries, Some(&new));
    let made = Made::read_all(id.clone(), &new);
    made.write(&store.dir);
    objects::remember(key, made);
    id
}

/// Run git for [`tree`], with temporary files in `scratch`. The objects go to the object directory
/// `objects`, or to that of the repository.
fn make_tree(
    dir: &Path,
    scratch: &Path,
    entries: &[(EntryKind, &str, &str)],
    objects: Option<&Path>,
) -> String {
    let index = scratch.join("index");
    let ids = blobs(dir, scratch, entries, objects);
    let mut ids = ids.lines();
    let mut info = String::new();
    for (kind, path, content) in entries {
        let mode = match kind {
            EntryKind::Submodule => "160000",
            EntryKind::File => "100644",
            EntryKind::Executable => "100755",
            EntryKind::Symlink => "120000",
        };
        let id = match kind {
            EntryKind::Submodule => (*content).to_owned(),
            _ => ids.next().expect("an id for each blob").to_owned(),
        };
        info.push_str(&format!("{mode} {id}\t{path}\n"));
    }
    let mut env = vec![("GIT_INDEX_FILE", index.as_path())];
    env.extend(objects.map(|objects| ("GIT_OBJECT_DIRECTORY", objects)));
    run_with(
        dir,
        &["update-index", "--index-info"],
        info.as_bytes(),
        &env,
    );
    run_with(dir, &["write-tree", "--missing-ok"], b"", &env)
}

/// Write the content of each entry of `entries` but submodules as a blob to the object directory
/// `objects`, or to that of the repository at `dir`, with one git process, and return the ids, one
/// per line in order.
///
/// The contents go to files in `scratch`, as is, and git reads their paths from a file: with the
/// paths written to a pipe before the ids are read, git would stop once the pipe for the ids is
/// full, which a tree of some thousand entries does.
fn blobs(
    dir: &Path,
    scratch: &Path,
    entries: &[(EntryKind, &str, &str)],
    objects: Option<&Path>,
) -> String {
    let mut paths = String::new();
    for (number, (kind, _, content)) in entries.iter().enumerate() {
        if *kind == EntryKind::Submodule {
            continue;
        }
        let path = scratch.join(format!("blob-{number}"));
        std::fs::write(&path, content).expect("write the content of a blob");
        paths.push_str(path.to_str().expect("temporary paths are UTF-8"));
        paths.push('\n');
    }
    if paths.is_empty() {
        return String::new();
    }
    let list = scratch.join("paths");
    std::fs::write(&list, paths).expect("write the paths of the blobs");
    let args = ["hash-object", "-w", "--no-filters", "--stdin-paths"];
    let mut cmd = Command::new("git");
    isolate(&mut cmd);
    if let Some(objects) = objects {
        cmd.env("GIT_OBJECT_DIRECTORY", objects);
    }
    let out = cmd
        .current_dir(dir)
        .args(args)
        .stdin(std::fs::File::open(&list).expect("open the paths of the blobs"))
        .output()
        .unwrap_or_else(|err| panic!("running git {args:?}: {err}"));
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("git output is UTF-8")
}

/// Write a blob with `content`, as is, to the object database of the repository at `dir` and return
/// its id.
///
/// As with [`tree`], git runs once for the same content in a process.
pub fn blob(dir: &Path, content: &[u8]) -> String {
    let args = ["hash-object", "-w", "--no-filters", "--stdin"];
    let Some(store) = Store::of(dir) else {
        return run_with(dir, &args, content, &[]);
    };
    let key = Key::Blob(store.format, content.to_owned());
    if let Some(made) = objects::find(&key) {
        made.write(&store.dir);
        return made.id.clone();
    }
    let id = run_with(dir, &args, content, &[]);
    if let Some(made) = Made::read_one(&id, &store.dir) {
        objects::remember(key, made);
    }
    id
}

/// Create a commit of `tree` with `parents` and `message`, without changing any ref, and return
/// its id.
///
/// As with [`tree`], git runs once for the same arguments in a process, if they are full ids:
/// others, such as `HEAD` or `main^{tree}`, mean something else in each repository.
pub fn commit_tree(dir: &Path, tree: &str, parents: &[&str], message: &str) -> String {
    let mut args = vec!["commit-tree", tree, "-m", message];
    for parent in parents {
        args.extend(["-p", parent]);
    }
    let full_ids = is_full_id(tree) && parents.iter().all(|parent| is_full_id(parent));
    let Some(store) = Store::of(dir).filter(|_| full_ids) else {
        return run(dir, &args);
    };
    let key = Key::Commit(args.iter().map(|arg| (*arg).to_owned()).collect());
    if let Some(made) = objects::find(&key) {
        made.write(&store.dir);
        return made.id.clone();
    }
    let id = run(dir, &args);
    if let Some(made) = Made::read_one(&id, &store.dir) {
        objects::remember(key, made);
    }
    id
}

/// The id of the empty tree in the object format of the repository at `dir`.
pub fn empty_tree(dir: &Path) -> String {
    run_with(dir, &["hash-object", "-t", "tree", "--stdin"], b"", &[])
}

/// `path` as a shell script sees it: with `/` as the separator, which the shell that comes with
/// Git for Windows accepts, where it would take `\` as an escape.
pub fn shell_path(path: &Path) -> String {
    path.to_str()
        .expect("temporary paths are UTF-8")
        .replace('\\', "/")
}

/// A `credential.helper` value that runs the shell script at `script`.
///
/// The value is a shell command, so that git and gix start the script the same way on every
/// platform: both run it through the shell, and gix passes the action as `$1` because the
/// command already refers to `"$@"`. A plain path would be started by gix either directly,
/// through the `#!/bin/sh` line that Windows cannot follow, or through the shell without
/// quoting, depending on the characters in the path.
pub fn credential_helper(script: &Path) -> String {
    format!("!sh '{}' \"$@\"", shell_path(script))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every directory and file below `root`, with the content and, on Unix, the permissions.
    fn listing(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>, u32)> {
        let mut items = Vec::new();
        let mut pending = vec![PathBuf::new()];
        while let Some(relative) = pending.pop() {
            for entry in std::fs::read_dir(root.join(&relative)).expect("readable directory") {
                let relative = relative.join(entry.expect("readable directory entry").file_name());
                let metadata =
                    std::fs::symlink_metadata(root.join(&relative)).expect("readable metadata");
                #[cfg(unix)]
                let mode = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions());
                #[cfg(not(unix))]
                let mode = u32::from(metadata.permissions().readonly());
                if metadata.is_dir() {
                    pending.push(relative.clone());
                    items.push((relative, None, mode));
                } else {
                    let content = std::fs::read(root.join(&relative)).expect("readable file");
                    items.push((relative, Some(content), mode));
                }
            }
        }
        items.sort();
        items
    }

    /// A repository written from the template is the one `git init` and `git config` make: the
    /// same directories, empty ones included, files, permissions and configuration.
    #[test]
    fn repositories_are_written_as_git_init_makes_them() {
        for format in Format::ALL {
            for bare in [false, true] {
                let scratch = tempfile::tempdir().expect("create temporary directory");
                let ours = scratch.path().join("ours");
                init(&ours, format, bare);
                let theirs = scratch.path().join("theirs");
                std::fs::create_dir_all(&theirs).expect("create repository directory");
                let object_format = format!("--object-format={}", format.as_str());
                let mut args = vec!["init", "--quiet", "--initial-branch=main", &object_format];
                if bare {
                    args.push("--bare");
                }
                run(&theirs, &args);
                run(&theirs, &["config", "user.name", NAME]);
                run(&theirs, &["config", "user.email", EMAIL]);
                run(&theirs, &["config", "maintenance.auto", "false"]);
                assert_eq!(listing(&ours), listing(&theirs), "{format:?} bare={bare}");
                let config = |dir: &Path| run(dir, &["config", "--list", "--local"]);
                assert_eq!(config(&ours), config(&theirs), "{format:?} bare={bare}");
                assert!(!config(&ours).is_empty());
            }
        }
    }

    /// The id is that of `HEAD`, whether its file has it or git is asked.
    #[test]
    fn commits_return_the_id_of_head() {
        for format in Format::ALL {
            let scratch = tempfile::tempdir().expect("create temporary directory");
            let repo = scratch.path().join("repo");
            init(&repo, format, false);
            let mut number = 0;
            let mut check = |dir: &Path, what: &str| {
                number += 1;
                let id = commit(dir, "file", &format!("{number}\n"), "message");
                assert_eq!(id, run(dir, &["rev-parse", "HEAD"]), "{format:?} {what}");
            };
            check(&repo, "a new branch");
            run(&repo, &["pack-refs", "--all"]);
            check(&repo, "a packed ref");
            run(
                &repo,
                &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
            );
            run(&repo, &["symbolic-ref", "HEAD", "refs/heads/alias"]);
            check(&repo, "a symbolic ref");
            run(&repo, &["checkout", "--quiet", "--detach"]);
            check(&repo, "a detached HEAD");
            run(&repo, &["worktree", "add", "--quiet", "../linked"]);
            let linked = scratch.path().join("linked");
            assert_eq!(own_git_dir(&linked), None);
            check(&linked, "a linked worktree");
            assert_eq!(own_git_dir(&repo), Some(repo.join(".git")));
        }
    }

    /// Only a ref whose own file has its id is read without git.
    #[test]
    fn loose_refs_are_told_from_others() {
        let scratch = tempfile::tempdir().expect("create temporary directory");
        let repo = scratch.path();
        init(repo, Format::Sha1, false);
        let git_dir = repo.join(".git");
        let id = commit(repo, "file", "1\n", "message");
        run(
            repo,
            &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
        );
        assert_eq!(loose_ref(&git_dir, "refs/heads/main"), Some(id));
        assert_eq!(loose_ref(&git_dir, "refs/heads/alias"), None);
        assert_eq!(loose_ref(&git_dir, "refs/heads/none"), None);
        run(repo, &["pack-refs", "--all"]);
        assert_eq!(loose_ref(&git_dir, "refs/heads/main"), None);
    }

    /// Blobs are the same whether git makes them, for the first repository, or they are written
    /// from memory, for the second. `core.autocrlf` does not count.
    #[test]
    fn blobs_are_written_again_as_git_makes_them() {
        for format in Format::ALL {
            let scratch = tempfile::tempdir().expect("create temporary directory");
            // Content of this test only, so that no other test has made these blobs before: one
            // that `core.autocrlf` would change if it counted, and one that is not text.
            let contents = [&b"a blob written again\r\n"[..], b"written again\0\xff"];
            let made = ["first", "second"].map(|name| {
                let repo = scratch.path().join(name);
                init(&repo, format, false);
                run(&repo, &["config", "core.autocrlf", "input"]);
                let ids = contents.map(|content| {
                    let key = Key::Blob(format, content.to_owned());
                    assert_eq!(objects::find(&key).is_some(), name == "second", "{name}");
                    let id = blob(&repo, content);
                    let shown = output(&repo, &["cat-file", "blob", &id]);
                    assert_eq!(shown.stdout, content, "{format:?} {name}");
                    id
                });
                (ids, listing(&repo.join(".git/objects")))
            });
            assert_eq!(made[0], made[1], "{format:?}");
        }
    }

    /// Trees and commits are the same whether git makes them, for the first repository, or they
    /// are written from memory, for the second: the objects that git's own commands write to the
    /// third, with their paths, content and permissions.
    #[test]
    fn objects_are_written_again_as_git_makes_them() {
        for format in Format::ALL {
            let scratch = tempfile::tempdir().expect("create temporary directory");
            let submodule = "1".repeat(id_length(format));
            // Content of this test only, so that no other test has made these objects before.
            let entries = [
                (EntryKind::File, "file", "written again\n"),
                (
                    EntryKind::Executable,
                    "dir/run",
                    "written again, executable\n",
                ),
                (EntryKind::Symlink, "dir/sub/link", "written-again"),
                (EntryKind::File, "nul", "written\0again"),
                (EntryKind::Submodule, "module", submodule.as_str()),
            ];
            // The last two differ in the kind only.
            let contents = [
                &entries[..],
                &[],
                &[(EntryKind::File, "file", "written again, kind\n")],
                &[(EntryKind::Executable, "file", "written again, kind\n")],
            ];
            let made = ["first", "second"].map(|name| {
                let repo = scratch.path().join(name);
                init(&repo, format, false);
                let trees = contents.map(|entries| tree(&repo, entries));
                for entries in contents {
                    assert!(objects::find(&Key::tree(format, entries)).is_some());
                }
                let parent = commit_tree(&repo, &trees[1], &[], "written again: parent");
                let commit = commit_tree(&repo, &trees[0], &[&parent], "written again");
                run(&repo, &["update-ref", "refs/heads/main", &commit]);
                fsck(&repo);
                (trees, parent, commit, listing(&repo.join(".git/objects")))
            });
            let repo = scratch.path().join("third");
            init(&repo, format, false);
            let trees = contents.map(|entries| {
                let index = tempfile::tempdir().expect("create temporary directory");
                let index = index.path().join("index");
                let env = [("GIT_INDEX_FILE", index.as_path())];
                let mut info = String::new();
                for (kind, path, content) in entries {
                    let args = ["hash-object", "-w", "--no-filters", "--stdin"];
                    let blob = || run_with(&repo, &args, content.as_bytes(), &[]);
                    let (mode, id) = match kind {
                        EntryKind::File => ("100644", blob()),
                        EntryKind::Executable => ("100755", blob()),
                        EntryKind::Symlink => ("120000", blob()),
                        EntryKind::Submodule => ("160000", (*content).to_owned()),
                    };
                    info.push_str(&format!("{mode} {id}\t{path}\n"));
                }
                let args = ["update-index", "--index-info"];
                run_with(&repo, &args, info.as_bytes(), &env);
                run_with(&repo, &["write-tree", "--missing-ok"], b"", &env)
            });
            let args = ["commit-tree", &trees[1], "-m", "written again: parent"];
            let parent = run(&repo, &args);
            let args = [
                "commit-tree",
                &trees[0],
                "-m",
                "written again",
                "-p",
                &parent,
            ];
            let commit = run(&repo, &args);
            let expected = (trees, parent, commit, listing(&repo.join(".git/objects")));
            assert_eq!(made[0], expected, "{format:?}: made by git");
            assert_eq!(made[1], expected, "{format:?}: written from memory");
        }
    }

    fn id_length(format: Format) -> usize {
        match format {
            Format::Sha1 => 40,
            Format::Sha256 => 64,
        }
    }

    /// A commit whose tree or parent is named by a ref is made in each repository, as the name
    /// stands for another object there.
    #[test]
    fn commits_of_named_objects_are_made_in_each_repository() {
        for content in ["one\n", "two\n"] {
            let scratch = tempfile::tempdir().expect("create temporary directory");
            let repo = scratch.path();
            init(repo, Format::Sha1, false);
            let named = tree(repo, &[(EntryKind::File, "file", content)]);
            let empty = tree(repo, &[]);
            let parent = commit_tree(repo, &named, &[], "parent");
            run(repo, &["update-ref", "refs/heads/main", &parent]);
            let made = |tree: &str, parents: &[&str]| {
                let commit = commit_tree(repo, tree, parents, "child");
                run(repo, &["show", "--no-patch", "--format=%T %P", &commit])
            };
            assert_eq!(made("main^{tree}", &[]), named, "{content:?}");
            let expected = format!("{empty} {parent}");
            assert_eq!(made(&empty, &["main"]), expected, "{content:?}");
        }
    }
}

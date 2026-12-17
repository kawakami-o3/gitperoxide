//! Running the git CLI isolated from the user's configuration and environment.

use std::path::Path;
use std::process::{Command, Output};

/// The object format of a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// Create a repository at `dir` with `format`.
///
/// The identity is written to its configuration, since gix reads it from there to write reflogs.
pub fn init(dir: &Path, format: Format, bare: bool) {
    std::fs::create_dir_all(dir).expect("create repository directory");
    let mut args = vec!["init", "--quiet", "--initial-branch=main"];
    let object_format = format!("--object-format={}", format.as_str());
    args.push(&object_format);
    if bare {
        args.push("--bare");
    }
    run(dir, &args);
    run(dir, &["config", "user.name", NAME]);
    run(dir, &["config", "user.email", EMAIL]);
}

/// Write `content` to `file` in the worktree at `dir`, commit it, and return the new commit id.
pub fn commit(dir: &Path, file: &str, content: &str, message: &str) -> String {
    std::fs::write(dir.join(file), content).expect("write file to commit");
    run(dir, &["add", file]);
    run(dir, &["commit", "--quiet", "-m", message]);
    run(dir, &["rev-parse", "HEAD"])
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
pub fn tree(dir: &Path, entries: &[(EntryKind, &str, &str)]) -> String {
    let scratch = tempfile::tempdir().expect("create temporary directory");
    let index = scratch.path().join("index");
    let mut info = String::new();
    for (kind, path, content) in entries {
        let (mode, id) = match kind {
            EntryKind::Submodule => ("160000", (*content).to_owned()),
            kind => {
                let id = run_with(
                    dir,
                    &["hash-object", "-w", "--no-filters", "--stdin"],
                    content.as_bytes(),
                    &[],
                );
                let mode = match kind {
                    EntryKind::File => "100644",
                    EntryKind::Executable => "100755",
                    _ => "120000",
                };
                (mode, id)
            }
        };
        info.push_str(&format!("{mode} {id}\t{path}\n"));
    }
    let env = [("GIT_INDEX_FILE", index.as_path())];
    run_with(
        dir,
        &["update-index", "--index-info"],
        info.as_bytes(),
        &env,
    );
    run_with(dir, &["write-tree", "--missing-ok"], b"", &env)
}

/// Create a commit of `tree` with `parents` and `message`, without changing any ref, and return
/// its id.
pub fn commit_tree(dir: &Path, tree: &str, parents: &[&str], message: &str) -> String {
    let mut args = vec!["commit-tree", tree, "-m", message];
    for parent in parents {
        args.extend(["-p", parent]);
    }
    run(dir, &args)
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

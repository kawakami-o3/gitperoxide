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
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null)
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

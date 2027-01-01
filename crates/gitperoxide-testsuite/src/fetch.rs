//! Fetch scenarios: one server repository, and for each implementation a client that fetches from
//! it. What the fetch leaves behind is compared.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use gitperoxide::fetch;
use gitperoxide::gix;

use crate::driver::open;
use crate::git::{self, EntryKind, Format, ReflogLine};
use crate::server::{Request, Server};
use crate::tls;

/// A repository of a scenario, on either side.
pub struct Repo {
    /// The worktree, or the repository if it is bare.
    pub path: PathBuf,
    /// The git directory.
    pub git_dir: PathBuf,
}

impl Repo {
    /// Create one.
    pub fn init(path: &Path, format: Format, bare: bool) -> Repo {
        git::init(path, format, bare);
        Repo {
            path: path.to_owned(),
            git_dir: if bare {
                path.to_owned()
            } else {
                path.join(".git")
            },
        }
    }

    /// Run git in it.
    pub fn git(&self, args: &[&str]) -> String {
        git::run(&self.path, args)
    }

    /// Add a commit to the ref `name`, with a file called like the message, and return it.
    pub fn commit(&self, name: &str, message: &str) -> String {
        let parent =
            git::loose_ref(&self.git_dir, name).or_else(|| git::rev_parse(&self.path, name));
        let commit = self.commit_on(parent.as_deref(), message);
        self.git(&["update-ref", name, &commit]);
        commit
    }

    /// Make a commit that no ref points to.
    pub fn commit_on(&self, parent: Option<&str>, message: &str) -> String {
        let content = format!("{message}\n");
        let tree = git::tree(
            &self.path,
            &[
                (EntryKind::File, message, &content),
                (EntryKind::File, "dir/file", &content),
            ],
        );
        let parents: Vec<&str> = parent.into_iter().collect();
        git::commit_tree(&self.path, &tree, &parents, message)
    }

    /// The value of `rev`.
    pub fn id(&self, rev: &str) -> String {
        git::rev_parse(&self.path, rev).unwrap_or_else(|| panic!("{rev} resolves"))
    }

    /// Append `text` to the configuration.
    pub fn configure(&self, text: &str) {
        let path = self.git_dir.join("config");
        let mut config = std::fs::read_to_string(&path).expect("read the configuration");
        config.push_str(text);
        std::fs::write(path, config).expect("write the configuration");
    }

    /// Delete the loose object `id`, unpacking the packs first.
    pub fn remove_object(&self, id: &str) {
        let packs = self.git_dir.join("objects/pack");
        for entry in std::fs::read_dir(&packs).into_iter().flatten() {
            let path = entry.expect("readable entry").path();
            if path
                .extension()
                .is_some_and(|extension| extension == "pack")
            {
                let aside = self.git_dir.join("aside.pack");
                std::fs::rename(&path, &aside).expect("move the pack");
                for other in ["idx", "rev"] {
                    std::fs::remove_file(path.with_extension(other)).ok();
                }
                let pack = std::fs::read(&aside).expect("read the pack");
                git::run_with(&self.path, &["unpack-objects", "-q"], &pack, &[]);
                std::fs::remove_file(aside).expect("remove the pack");
            }
        }
        let path = self.git_dir.join("objects").join(&id[..2]).join(&id[2..]);
        std::fs::remove_file(path).expect("remove the object");
    }

    /// What a fetch changes.
    pub fn state(&self) -> State {
        let refs = git::output(
            &self.path,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname) %(symref)",
            ],
        );
        State {
            refs: String::from_utf8_lossy(&refs.stdout)
                .lines()
                .map(str::to_owned)
                .collect(),
            head: std::fs::read_to_string(self.git_dir.join("HEAD")).expect("readable HEAD"),
            reflogs: git::reflogs(&self.git_dir)
                .into_iter()
                .map(|line| ReflogLine {
                    message: without_arguments(&line.message),
                    ..line
                })
                .collect(),
            fetch_head: std::fs::read_to_string(self.git_dir.join("FETCH_HEAD")).ok(),
        }
    }

    /// Files that an operation must not leave behind, below the git directory.
    pub fn leftovers(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut pending = vec![self.git_dir.clone()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(dir).expect("readable directory") {
                let path = entry.expect("readable entry").path();
                if path.is_dir() {
                    pending.push(path);
                } else if path
                    .extension()
                    .is_some_and(|extension| extension == "keep" || extension == "lock")
                {
                    found.push(path);
                }
            }
        }
        found
    }
}

/// git puts the arguments of the command into reflog messages (`fetch origin: …`).
fn without_arguments(message: &str) -> String {
    match message.split_once(": ") {
        Some((command, rest)) if command.starts_with("fetch") => format!("fetch: {rest}"),
        _ => message.to_owned(),
    }
}

/// What a fetch changes in a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    /// Every ref with its value and what it points to if it is symbolic.
    pub refs: Vec<String>,
    /// The content of `HEAD`.
    pub head: String,
    /// The lines of all reflogs.
    pub reflogs: Vec<ReflogLine>,
    /// The content of `FETCH_HEAD`.
    pub fetch_head: Option<String>,
}

/// What a fetch did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// Whether it succeeded, for all refs.
    pub success: bool,
    /// The state it left.
    pub state: State,
    /// The method and path of each request it made.
    pub requests: Vec<(String, String)>,
}

/// Fetch with `git fetch <name>` and `args` before that.
pub fn git_fetch(repo: &Path, args: &[&str], name: &str) -> (bool, String) {
    let mut all = vec!["fetch"];
    all.extend(args);
    all.push(name);
    let out = git::output(repo, &all);
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Fetch with gitperoxide, after `configure` adjusted the fetch. Proxies are disabled.
pub fn fetch(
    repo: &Path,
    name: &str,
    configure: impl FnOnce(fetch::Prepare<'_>) -> fetch::Prepare<'_>,
) -> Result<fetch::Outcome, fetch::Error> {
    let repo = open(repo);
    run(fetch::prepare(&repo, name.into()), configure)
}

/// As [`fetch()`], from `url` instead of a remote.
pub fn fetch_url(
    repo: &Path,
    url: &str,
    configure: impl FnOnce(fetch::Prepare<'_>) -> fetch::Prepare<'_>,
) -> Result<fetch::Outcome, fetch::Error> {
    let repo = open(repo);
    run(fetch::prepare_url(&repo, url.into()), configure)
}

fn run<'repo>(
    prepare: fetch::Prepare<'repo>,
    configure: impl FnOnce(fetch::Prepare<'repo>) -> fetch::Prepare<'repo>,
) -> Result<fetch::Outcome, fetch::Error> {
    tls::install_crypto_provider();
    let prepare = prepare.with_http_client(Box::new(|builder| Ok(builder.no_proxy())));
    configure(prepare).execute(&mut gix::progress::Discard, &AtomicBool::new(false))
}

/// The pack of `objects` in `repo`, which need not be complete.
pub fn pack(repo: &Repo, objects: &[&str]) -> Vec<u8> {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let base = dir.path().join("p");
    let input = objects.join("\n") + "\n";
    let id = git::run_with(
        &repo.path,
        &["pack-objects", "-q", base.to_str().expect("UTF-8")],
        input.as_bytes(),
        &[],
    );
    std::fs::read(dir.path().join(format!("p-{id}.pack"))).expect("read the pack")
}

/// The requests that `server` got since the first `before`, without what differs between clients.
pub fn requests_since(server: &Server, before: usize) -> Vec<(String, String)> {
    server.requests()[before..]
        .iter()
        .map(|Request { method, path, .. }| (method.clone(), path.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A commit has the one before as its parent, whether the ref is loose or packed.
    #[test]
    fn commits_follow_the_one_before() {
        let scratch = tempfile::tempdir().expect("create temporary directory");
        let repo = Repo::init(&scratch.path().join("repo"), Format::Sha1, true);
        let parents = |id: &str| repo.git(&["log", "-1", "--format=%P", id]);
        let first = repo.commit("refs/heads/main", "c1");
        assert_eq!(parents(&first), "");
        let second = repo.commit("refs/heads/main", "c2");
        assert_eq!(parents(&second), first);
        repo.git(&["pack-refs", "--all"]);
        assert_eq!(parents(&repo.commit("refs/heads/main", "c3")), second);
    }
}

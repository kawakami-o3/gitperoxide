//! Clone scenarios: one server repository, and a clone of it made by each implementation.

use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::AtomicBool;

use gitperoxide::clone;
use gitperoxide::gix;

use crate::fetch::{Repo, State};
use crate::git;
use crate::snapshot::{self, Item};
use crate::tls;

/// Settings of the user, as keys and values, that apply to repositories that are created.
pub type Settings<'a> = &'a [(&'a str, &'a str)];

/// Run `git clone` with `url` and `directory` in `dir`, with `settings` as the global
/// configuration, written to a file in `dir`.
pub fn git_clone(dir: &Path, settings: Settings<'_>, url: &str, directory: &str) -> Output {
    let global = dir.join("git-global-config");
    std::fs::write(&global, "").expect("write the configuration");
    for (key, value) in settings {
        let file = global.to_str().expect("UTF-8");
        git::run(dir, &["config", "--file", file, "--add", key, value]);
    }
    let mut cmd = Command::new("git");
    git::isolate(&mut cmd);
    cmd.env("GIT_CONFIG_GLOBAL", &global)
        .current_dir(dir)
        .args(["clone", "--quiet", url, directory])
        .output()
        .expect("run git clone")
}

/// Options to open a repository with `settings`, and an identity, but no configuration from files
/// and the environment.
pub fn options(settings: Settings<'_>) -> gix::open::Options {
    let identity = [("user.name", git::NAME), ("user.email", git::EMAIL)];
    gix::open::Options::isolated().config_overrides(
        identity
            .iter()
            .chain(settings)
            .map(|(key, value)| format!("{key}={value}")),
    )
}

/// Clone with gitperoxide, after `configure` adjusted the clone. Proxies are disabled.
pub fn clone(
    url: &str,
    directory: &Path,
    settings: Settings<'_>,
    configure: impl FnOnce(clone::Prepare) -> clone::Prepare,
) -> Result<clone::Outcome, clone::Error> {
    tls::install_crypto_provider();
    let prepare = clone::prepare(url.into(), directory)
        .with_open_options(options(settings))
        .with_http_client(Box::new(|builder| Ok(builder.no_proxy())));
    configure(prepare).execute(&mut gix::progress::Discard, &AtomicBool::new(false))
}

/// The repository that a clone into `directory` made.
pub fn cloned(directory: &Path) -> Repo {
    Repo {
        path: directory.to_owned(),
        git_dir: directory.join(".git"),
    }
}

/// What a clone leaves behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clone {
    /// The refs and reflogs.
    pub state: State,
    /// The lines of `packed-refs`.
    pub packed_refs: Vec<String>,
    /// The configuration, sorted, without what describes the file system.
    pub config: Vec<String>,
    /// `git ls-files --stage`.
    pub index: String,
    /// The worktree.
    pub worktree: Vec<Item>,
    /// `git status --porcelain`.
    pub status: String,
    /// The files in `.git` that a template may have put there: their paths and content.
    pub from_template: Vec<(String, String)>,
}

impl Clone {
    /// Read that of the clone in `directory`.
    pub fn read(directory: &Path) -> Clone {
        let repo = cloned(directory);
        let mut config: Vec<String> = repo
            .git(&["config", "--local", "--list"])
            .lines()
            .filter(|line| {
                !line.starts_with("core.")
                    || line.starts_with("core.bare")
                    || line.starts_with("core.logallrefupdates")
                    || line.starts_with("core.repositoryformatversion")
            })
            .map(str::to_owned)
            .collect();
        config.sort();
        let packed = std::fs::read_to_string(repo.git_dir.join("packed-refs"));
        Clone {
            state: repo.state(),
            packed_refs: packed
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect(),
            config,
            index: repo.git(&["ls-files", "--stage"]),
            worktree: snapshot::worktree(directory),
            status: repo.git(&["status", "--porcelain"]),
            from_template: from_template(&repo.git_dir),
        }
    }
}

/// Files that are not part of every repository, other than the samples.
fn from_template(git_dir: &Path) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for item in snapshot::worktree(git_dir) {
        let known = [
            "HEAD",
            "config",
            "description",
            "index",
            "info/exclude",
            "packed-refs",
            "FETCH_HEAD",
            "hooks/docs.url",
        ];
        let below = ["objects", "refs", "logs"];
        let top = item.path.split('/').next().unwrap_or_default();
        if known.contains(&item.path.as_str())
            || below.contains(&top)
            || item.path.ends_with(".sample")
        {
            continue;
        }
        let shown = match item.kind {
            snapshot::ItemKind::Directory => continue,
            kind => format!("{kind:?}"),
        };
        found.push((item.path, shown));
    }
    found
}

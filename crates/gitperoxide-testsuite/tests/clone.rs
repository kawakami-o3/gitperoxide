//! Scenarios of clones that are compared with `git clone`, for all object formats and, where it
//! matters, versions of the protocol.

use std::path::Path;

use gitperoxide_testsuite::clone::{Clone, clone, git_clone};
use gitperoxide_testsuite::fetch::{Repo, fetch, requests_since};
use gitperoxide_testsuite::git::{self, EntryKind, Format};
use gitperoxide_testsuite::server::Server;

const ALL_VERSIONS: &[&str] = &["2", "1", "0"];

/// Builds the repository to clone.
type Build = fn(&Repo);

struct Scenario {
    name: &'static str,
    /// Builds the repository to clone, which is empty before.
    server: Build,
    settings: Vec<(String, String)>,
    versions: &'static [&'static str],
    /// Capabilities that the server does not tell.
    hidden: &'static [&'static str],
    /// Prepares the directory that both clones are made in, as `clone`.
    prepare: fn(&Path),
}

impl Default for Scenario {
    fn default() -> Self {
        Scenario {
            name: "",
            server: two_branches,
            settings: Vec::new(),
            versions: &["2"],
            hidden: &[],
            prepare: |_| {},
        }
    }
}

fn settings(of: &[(&str, &str)]) -> Vec<(String, String)> {
    of.iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

/// `main` with two commits, `topic` with one more on the first of them, and tags.
fn two_branches(srv: &Repo) {
    srv.commit("refs/heads/main", "c1");
    srv.git(&["branch", "topic", "main"]);
    srv.commit("refs/heads/main", "c2");
    srv.commit("refs/heads/topic", "t1");
    srv.git(&["tag", "light", "topic"]);
    srv.git(&["tag", "-a", "-m", "m", "annotated", "main~1"]);
    srv.git(&["tag", "-a", "-m", "m", "nested", "annotated"]);
    // No branch leads to this one.
    let apart = srv.commit_on(None, "apart");
    srv.git(&["tag", "apart", &apart]);
}

/// Run `scenario` with git and gitperoxide, and compare what they leave and ask for.
fn check(scenario: &Scenario) {
    for format in Format::ALL {
        for version in scenario.versions {
            let what = format!("{} ({}, v{version})", scenario.name, format.as_str());
            let dir = tempfile::tempdir().expect("create temporary directory");
            let root = dir.path().join("root");
            let srv = Repo::init(&root.join("srv.git"), format, true);
            (scenario.server)(&srv);
            let server = Server::start(&root);
            server.hide_capabilities(scenario.hidden);
            let url = server.url("srv.git");
            let mut settings: Vec<(&str, &str)> = scenario
                .settings
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            settings.push(("protocol.version", version));

            let places = ["git", "own"].map(|name| {
                let place = dir.path().join(name);
                std::fs::create_dir(&place).expect("create directory");
                (scenario.prepare)(&place);
                place
            });
            let [git, own] = &places;
            let out = git_clone(git, &settings, &url, "clone");
            assert!(
                out.status.success(),
                "{what}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let requests = server.requests().len();
            let of_git = requests_since(&server, 0);
            let outcome = clone(&url, &own.join("clone"), &settings, |prepare| prepare)
                .unwrap_or_else(|err| panic!("{what}: {err:?}"));
            assert_eq!(requests_since(&server, requests), of_git, "{what}");

            let [git, own] = places.map(|place| place.join("clone"));
            assert_eq!(Clone::read(&own), Clone::read(&git), "{what}");
            git::fsck(&own);
            assert_eq!(outcome.url, url);
            assert_eq!(
                outcome.head_is_unborn(),
                git::rev_parse(&own, "HEAD").is_none()
            );
            let remote = outcome.remote_name.to_string();
            drop(outcome);

            // There is nothing more to fetch.
            let own = gitperoxide_testsuite::clone::cloned(&own);
            let state = own.state();
            if !state.refs.is_empty() {
                let outcome = fetch(&own.path, &remote, |prepare| prepare).expect("fetched");
                assert!(outcome.is_complete());
                let again = own.state();
                assert_eq!((&again.refs, &again.reflogs), (&state.refs, &state.reflogs));
                own.git(&["fetch", "--quiet"]);
                let again = own.state();
                assert_eq!((again.refs, again.reflogs), (state.refs, state.reflogs));
            }
        }
    }
}

trait IsUnborn {
    fn head_is_unborn(&self) -> bool;
}

impl IsUnborn for gitperoxide::clone::Outcome {
    fn head_is_unborn(&self) -> bool {
        let unborn = matches!(self.head, gitperoxide::clone::Head::Unborn(_));
        assert_eq!(self.checkout.is_none(), unborn);
        unborn
    }
}

#[test]
fn branches_and_tags() {
    check(&Scenario {
        name: "branches and tags",
        versions: ALL_VERSIONS,
        ..Default::default()
    });
}

#[test]
fn files_are_checked_out() {
    check(&Scenario {
        name: "files",
        server: |srv| {
            let commit = srv.commit_on(None, "sub");
            let mut entries = vec![
                (EntryKind::File, ".gitattributes", "*.crlf eol=crlf\n"),
                (EntryKind::File, "a.crlf", "one\ntwo\n"),
                (EntryKind::File, "dir/deep/file", "x"),
                (EntryKind::File, "empty", ""),
                (EntryKind::File, ".gitignore", "ignored\n"),
                (EntryKind::File, "ignored", "but tracked"),
                (EntryKind::Submodule, "sub", &commit),
                (
                    EntryKind::File,
                    ".gitmodules",
                    "[submodule \"sub\"]\n\tpath = sub\n\turl = ../sub\n",
                ),
            ];
            if cfg!(unix) {
                entries.push((EntryKind::Executable, "run", "#!/bin/sh\n"));
                entries.push((EntryKind::Symlink, "link", "dir/deep/file"));
            }
            let tree = git::tree(&srv.path, &entries);
            let commit = git::commit_tree(&srv.path, &tree, &[], "files");
            srv.git(&["update-ref", "refs/heads/main", &commit]);
        },
        // git's clone does not read this.
        settings: settings(&[("submodule.recurse", "true")]),
        ..Default::default()
    });
}

/// git reads the attributes of an executable `.gitattributes` too.
#[cfg(unix)]
#[test]
fn executable_gitattributes_apply() {
    check(&Scenario {
        name: "executable gitattributes",
        server: |srv| {
            let tree = git::tree(
                &srv.path,
                &[
                    (EntryKind::Executable, ".gitattributes", "*.crlf eol=crlf\n"),
                    (EntryKind::File, "a.crlf", "one\ntwo\n"),
                    (EntryKind::Executable, "dir/.gitattributes", "f eol=crlf\n"),
                    (EntryKind::File, "dir/f", "one\ntwo\n"),
                ],
            );
            let commit = git::commit_tree(&srv.path, &tree, &[], "files");
            srv.git(&["update-ref", "refs/heads/main", &commit]);
        },
        ..Default::default()
    });
}

/// A branch whose name the configuration has to quote: `"` in the subsection of
/// `branch.<name>`, and `#` and `;` in the value of `branch.<name>.merge`.
#[cfg(not(windows))]
const QUOTED_BRANCH: &str = "refs/heads/a/b\"c.d#e;";
/// Windows file names cannot have `"`, so neither can the file of the branch; `#` and `;` still
/// make the value quoted.
#[cfg(windows)]
const QUOTED_BRANCH: &str = "refs/heads/a/b.c.d#e;";

#[test]
fn head_follows_that_of_the_remote() {
    let scenarios: [(&'static str, Build); 8] = [
        ("another branch", |srv| {
            two_branches(srv);
            srv.git(&["symbolic-ref", "HEAD", "refs/heads/topic"]);
        }),
        ("a name to quote", |srv| {
            srv.commit(QUOTED_BRANCH, "c1");
            srv.git(&["symbolic-ref", "HEAD", QUOTED_BRANCH]);
        }),
        ("detached at no branch", |srv| {
            two_branches(srv);
            let commit = srv.commit_on(None, "other");
            srv.git(&["update-ref", "--no-deref", "HEAD", &commit]);
        }),
        ("detached at a branch", |srv| {
            two_branches(srv);
            srv.git(&["branch", "also", "topic"]);
            srv.git(&["update-ref", "--no-deref", "HEAD", "topic"]);
        }),
        ("a name that is not ASCII", |srv| {
            srv.commit("refs/heads/\u{30ac}", "c1");
            srv.git(&["symbolic-ref", "HEAD", "refs/heads/\u{30ac}"]);
        }),
        ("outside the branches", |srv| {
            two_branches(srv);
            let commit = srv.commit_on(None, "other");
            srv.git(&["update-ref", "refs/other/x", &commit]);
            srv.git(&["symbolic-ref", "HEAD", "refs/other/x"]);
        }),
        ("a branch that is not there", |srv| {
            two_branches(srv);
            srv.git(&["symbolic-ref", "HEAD", "refs/heads/gone"]);
        }),
        ("empty", |srv| {
            srv.git(&["symbolic-ref", "HEAD", "refs/heads/first"]);
        }),
    ];
    for (name, server) in scenarios {
        check(&Scenario {
            name,
            server,
            versions: ALL_VERSIONS,
            ..Default::default()
        });
    }
}

#[test]
fn head_is_guessed_if_the_remote_does_not_tell() {
    let same: fn(&Repo) = |srv| {
        srv.commit("refs/heads/a", "c0");
        srv.commit("refs/heads/b", "c1");
        for name in ["c", "main", "master", "trunk"] {
            srv.git(&["branch", name, "b"]);
        }
    };
    for (name, default) in [
        ("master", None),
        ("the default branch", Some("trunk")),
        ("a default branch with another value", Some("a")),
    ] {
        check(&Scenario {
            name,
            server: same,
            settings: default
                .map(|name| settings(&[("init.defaultBranch", name)]))
                .unwrap_or_default(),
            versions: &["1", "0"],
            hidden: &["symref"],
            ..Default::default()
        });
    }
    check(&Scenario {
        name: "the first one",
        server: |srv| {
            srv.commit("refs/heads/a", "c0");
            srv.commit("refs/heads/main", "c1");
            srv.git(&["branch", "b", "main"]);
        },
        versions: &["1", "0"],
        hidden: &["symref"],
        ..Default::default()
    });
    // Without a value, the older protocols do not tell where HEAD points.
    check(&Scenario {
        name: "the default branch is there",
        server: |srv| {
            two_branches(srv);
            srv.git(&["symbolic-ref", "HEAD", "refs/other/gone"]);
        },
        settings: settings(&[("init.defaultBranch", "topic")]),
        versions: ALL_VERSIONS,
        ..Default::default()
    });
}

#[test]
fn settings_are_followed() {
    for (name, of) in [
        (
            "the name of the remote",
            &[("clone.defaultRemoteName", "up/stream")][..],
        ),
        ("rebase always", &[("branch.autoSetupRebase", "always")]),
        ("rebase remote", &[("branch.autoSetupRebase", "remote")]),
        ("rebase local", &[("branch.autoSetupRebase", "local")]),
        ("no reflogs", &[("core.logAllRefUpdates", "false")]),
        ("all reflogs", &[("core.logAllRefUpdates", "always")]),
        ("no tags later", &[("remote.origin.tagOpt", "--no-tags")]),
        (
            "more refspecs",
            &[
                ("remote.origin.fetch", "+refs/heads/topic:refs/extra/topic"),
                ("remote.origin.fetch", "^refs/heads/none"),
            ],
        ),
        ("pruned tags", &[("fetch.pruneTags", "true")]),
        (
            "no HEAD later",
            &[("remote.origin.followRemoteHEAD", "never")],
        ),
        (
            "no object format",
            &[("init.defaultObjectFormat", "sha256")],
        ),
    ] {
        check(&Scenario {
            name,
            settings: settings(of),
            ..Default::default()
        });
    }
}

#[test]
fn branches_may_differ_only_in_case() {
    check(&Scenario {
        name: "case",
        server: |srv| {
            let ids: Vec<String> = ["c1", "c2", "c3", "c4"]
                .iter()
                .map(|message| srv.commit_on(None, message))
                .collect();
            let names = ["Dir", "Foo", "dir/x", "foo"];
            let lines: String = names
                .iter()
                .zip(&ids)
                .map(|(name, id)| format!("{id} refs/heads/{name}\n"))
                .collect();
            std::fs::write(
                srv.git_dir.join("packed-refs"),
                format!("# pack-refs with: peeled fully-peeled sorted \n{lines}"),
            )
            .expect("write packed refs");
            srv.git(&["symbolic-ref", "HEAD", "refs/heads/foo"]);
        },
        ..Default::default()
    });
}

#[test]
fn templates_are_copied() {
    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create directory");
        std::fs::write(path, content).expect("write file");
    }
    let dir = tempfile::tempdir().expect("create temporary directory");
    let template = dir.path().join("template");
    write(&template.join("hooks/pre-commit"), "#!/bin/sh\n");
    write(&template.join("hooks/plain"), "x");
    write(&template.join("hooks/.hidden"), "x");
    write(&template.join(".top"), "x");
    write(&template.join("info/exclude"), "*.tmp\n");
    write(&template.join("a/b/c"), "x");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let executable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(template.join("hooks/pre-commit"), executable)
            .expect("make it executable");
        std::os::unix::fs::symlink("b/c", template.join("a/link")).expect("create link");
    }
    let missing = dir.path().join("missing");
    for (name, path) in [
        ("template", git::shell_path(&template)),
        ("no template", String::new()),
        ("missing template", git::shell_path(&missing)),
    ] {
        check(&Scenario {
            name,
            settings: settings(&[("init.templateDir", &path)]),
            ..Default::default()
        });
    }
}

#[test]
fn an_empty_directory_is_used() {
    check(&Scenario {
        name: "empty directory",
        prepare: |dir| std::fs::create_dir(dir.join("clone")).expect("create directory"),
        ..Default::default()
    });
    #[cfg(unix)]
    check(&Scenario {
        name: "a link to an empty directory",
        prepare: |dir| {
            std::fs::create_dir(dir.join("real")).expect("create directory");
            std::os::unix::fs::symlink("real", dir.join("clone")).expect("create link");
        },
        ..Default::default()
    });
}
